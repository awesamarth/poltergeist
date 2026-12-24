// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Extended browser pointer actions.
//!
//! This module deliberately shares the exact-or-refused posture of the
//! original browser click tool. Every mutation is serialized by the real CDP
//! tab, then revalidates the native window, endpoint, tab, and (for refs) frame
//! identity before dispatch. It never activates a target or brings a page to
//! the foreground.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::action_record::{ActionEffect, ActionExecutionRecord, ActualDelivery};
use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef};
use crate::tool_args::ArgsExt;

use super::action_outcome::BrowserAction;
use super::cdp_ws::CdpConnection;
use super::engine::{BrowserEngine, ValidatedTab};
use super::input::{
    confirm_ref_point, ref_point, refuse_in_focus_emulation, trusted_ref_point,
    trusted_ref_point_in_place,
};
use super::platform::BrowserVisualActionKind;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::required_session_schema;
use super::store::{BrowserActionKind, FrameKind, FrameRef};
use super::tools::{browser_protected_resource_scope, browser_resource_ownership};

pub(crate) const REVEAL_LINK_ACTION: &str = "reveal_link";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerAction {
    Hover,
    RightClick,
    DoubleClick,
    Scroll,
    Drag,
}

impl PointerAction {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "hover" => Ok(Self::Hover),
            "right_click" => Ok(Self::RightClick),
            "double_click" => Ok(Self::DoubleClick),
            "scroll" => Ok(Self::Scroll),
            "drag" => Ok(Self::Drag),
            _ => Err(format!(
                "action must be hover, right_click, double_click, scroll, drag, or reveal_link, got {value:?}"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Hover => "hover",
            Self::RightClick => "right_click",
            Self::DoubleClick => "double_click",
            Self::Scroll => "scroll",
            Self::Drag => "drag",
        }
    }
}

fn visual_kind(action: PointerAction) -> BrowserVisualActionKind {
    match action {
        PointerAction::Hover => BrowserVisualActionKind::Hover,
        PointerAction::RightClick => BrowserVisualActionKind::RightClick,
        PointerAction::DoubleClick => BrowserVisualActionKind::DoubleClick,
        PointerAction::Scroll => BrowserVisualActionKind::Scroll,
        PointerAction::Drag => BrowserVisualActionKind::Drag,
    }
}

fn ref_declares_pointer_action(actions: &[BrowserActionKind], action: PointerAction) -> bool {
    match action {
        PointerAction::Scroll => actions
            .iter()
            .any(|kind| matches!(kind, BrowserActionKind::Scroll | BrowserActionKind::Pointer)),
        _ => actions.contains(&BrowserActionKind::Pointer),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputRoute {
    Trusted,
    DomEvent,
}

impl InputRoute {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "trusted" => Ok(Self::Trusted),
            "dom_event" => Ok(Self::DomEvent),
            _ => Err(format!(
                "input_route must be \"trusted\" or \"dom_event\", got {value:?}"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "trusted",
            Self::DomEvent => "dom_event",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Location {
    Ref(String),
    Coordinates(f64, f64),
}

#[derive(Debug, Clone, PartialEq)]
struct GestureRequest {
    action: PointerAction,
    route: InputRoute,
    /// `delivery_mode="foreground"`: the caller accepts that trusted input
    /// may activate the browser's own window (platforms whose trusted route
    /// cannot stay in the background, such as Linux Chromium).
    foreground: bool,
    origin: Location,
    destination: Option<Location>,
    delta_x: f64,
    delta_y: f64,
}

#[derive(Debug, PartialEq)]
enum PointerRequest<'a> {
    Gesture(GestureRequest),
    RevealLink { name: &'a str, href: &'a str },
}

fn explicit_session(args: &Value) -> Result<String, ToolResult> {
    let session = args
        .opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into());
    if session.is_empty() || session == "default" {
        return Err(ToolResult::error(
            "Browser targets and page refs are session-scoped capabilities - declare an explicit session (start_session) and pass its id on this call.",
        ));
    }
    Ok(session)
}

fn finite_pair(args: &Value, x_name: &str, y_name: &str) -> Result<Option<(f64, f64)>, String> {
    match (args.opt_f64(x_name), args.opt_f64(y_name)) {
        (None, None) => Ok(None),
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok(Some((x, y))),
        (Some(_), Some(_)) => Err(format!("{x_name} and {y_name} must be finite numbers")),
        _ => Err(format!("pass both {x_name} and {y_name}, or neither")),
    }
}

fn one_location(
    args: &Value,
    ref_name: &str,
    x_name: &str,
    y_name: &str,
) -> Result<Option<Location>, String> {
    let reference = args.opt_str(ref_name);
    let coords = finite_pair(args, x_name, y_name)?;
    match (reference, coords) {
        (Some(_), Some(_)) => Err(format!(
            "pass either {ref_name} or {x_name}/{y_name}, not both"
        )),
        (Some(reference), None) => Ok(Some(Location::Ref(reference))),
        (None, Some((x, y))) => Ok(Some(Location::Coordinates(x, y))),
        (None, None) => Ok(None),
    }
}

fn parse_request(args: &Value) -> Result<PointerRequest<'_>, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required string field: action".to_owned())?;
    if action == REVEAL_LINK_ACTION {
        let required = |field| {
            args.get(field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("action=reveal_link requires a non-empty string: {field}"))
        };
        return Ok(PointerRequest::RevealLink {
            name: required("name")?,
            href: required("href")?,
        });
    }

    let action = PointerAction::parse(action)?;
    let route = InputRoute::parse(
        args.get("input_route")
            .and_then(Value::as_str)
            .unwrap_or("trusted"),
    )?;
    let foreground = super::tools::parse_delivery_mode(args)?;
    let origin = one_location(args, "ref", "x", "y")?
        .ok_or_else(|| "browser_pointer needs a ref or x/y coordinates".to_owned())?;
    let destination = one_location(args, "destination_ref", "to_x", "to_y")?;

    if route == InputRoute::DomEvent && !matches!(origin, Location::Ref(_)) {
        return Err("input_route=dom_event requires a ref".into());
    }
    if action == PointerAction::Drag && destination.is_none() {
        return Err("action=drag requires destination_ref or to_x/to_y".into());
    }
    if action != PointerAction::Drag && destination.is_some() {
        return Err("destination_ref and to_x/to_y are valid only for action=drag".into());
    }

    let delta_x = args.opt_f64("delta_x").unwrap_or(0.0);
    let delta_y = args.opt_f64("delta_y").unwrap_or(0.0);
    if !delta_x.is_finite() || !delta_y.is_finite() {
        return Err("delta_x and delta_y must be finite numbers".into());
    }
    if action == PointerAction::Scroll && delta_x == 0.0 && delta_y == 0.0 {
        return Err("action=scroll requires a non-zero delta_x or delta_y".into());
    }
    if action != PointerAction::Scroll
        && (args.get("delta_x").is_some() || args.get("delta_y").is_some())
    {
        return Err("delta_x and delta_y are valid only for action=scroll".into());
    }

    Ok(PointerRequest::Gesture(GestureRequest {
        action,
        route,
        foreground,
        origin,
        destination,
        delta_x,
        delta_y,
    }))
}

struct ResolvedRef {
    external: String,
    backend_node_id: i64,
    frame: FrameRef,
    cdp_session: String,
}

/// A pointer gesture the page acknowledged, with no readback of its effect.
fn delivered(action: BrowserAction, delivery: ActualDelivery) -> ActionExecutionRecord {
    action
        .unverifiable(delivery)
        .build()
        .expect("a browser pointer record satisfies the stable contract")
}

fn same_exact_frame(left: &FrameRef, right: &FrameRef) -> bool {
    left.kind == right.kind
        && left.oopif_target_id == right.oopif_target_id
        && left.identity == right.identity
}

fn stale(message: impl Into<String>) -> BrowserRefusal {
    BrowserRefusal::new(BrowserRefusalCode::BrowserRefStale, message)
}

async fn resolve_object(
    conn: &CdpConnection,
    cdp_session: &str,
    backend_node_id: i64,
) -> Result<String, BrowserRefusal> {
    let resolved = conn
        .call(
            Some(cdp_session),
            "DOM.resolveNode",
            json!({ "backendNodeId": backend_node_id }),
        )
        .await
        .map_err(|_| stale("the ref's node no longer resolves in the live page"))?;
    resolved
        .get("object")
        .and_then(|object| object.get("objectId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| stale("the ref's node has no live object in the page"))
}

pub struct BrowserPointerTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserPointerTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_pointer".into(),
                description: "Perform hover, right-click, double-click, scroll, drag, or reveal a unique link in an exactly-bound browser tab. Semantic refs must declare pointer for hover, right-click, double-click, and drag; scroll accepts a scroll or pointer capability. The trusted route uses CDP Input events and refuses if standalone background posture cannot be preserved. The explicit dom_event route requires a page ref and synthesizes full-background DOM events. Never activates or brings a tab to the foreground.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": { "type": "string", "description": "Opaque target id minted by get_browser_state." },
                        "tab_id": { "type": "string", "description": "Opaque tab id minted by get_browser_state." },
                        "session": required_session_schema(),
                        "action": { "type": "string", "enum": ["hover", "right_click", "double_click", "scroll", "drag", "reveal_link", "draw"], "description": "Pointer action. scroll needs delta_x or delta_y; drag needs destination_ref or to_x/to_y; reveal_link needs name and href instead of a ref or coordinates." },
                        "name": { "type": "string", "minLength": 1, "description": "Required for reveal_link: exact link name from get_browser_state with links:true." },
                        "href": { "type": "string", "minLength": 1, "description": "Required for reveal_link: exact resolved link URL from get_browser_state with links:true." },
                        "input_route": { "type": "string", "enum": ["trusted", "dom_event"], "default": "trusted", "description": "trusted sends CDP Input events; dom_event synthesizes DOM events in the page and requires ref." },
                        "delivery_mode": { "type": "string", "enum": ["background", "foreground"], "default": "background", "description": "background (default) refuses trusted input where it would activate the browser window, including Linux Chromium and macOS Chromium configurations whose trusted route cannot stay in the background. foreground accepts that activation, for a browser whose window nobody else is using (for example inside a sandbox)." },
                        "ref": { "type": "string", "description": "Origin page ref. Alternative to x/y." },
                        "x": { "type": "number", "description": "Origin viewport x in CSS pixels." },
                        "y": { "type": "number", "description": "Origin viewport y in CSS pixels." },
                        "steps": { "type": "array", "minItems": 1, "maxItems": 200, "items": { "type": "object" }, "description": "draw: input for a canvas, in order, each step one of {\"key\":\"r\"} (a character, Escape, Enter, Backspace, Delete, Tab or an arrow key), {\"text\":\"...\"} (into the text box the page has focused; stops if none), {\"click\":[x,y]}, {\"double_click\":[x,y]}, {\"drag\":[[x,y],[x,y],...]}. Viewport CSS pixels." },
                        "destination_ref": { "type": "string", "description": "Drag destination page ref in the exact same frame." },
                        "to_x": { "type": "number", "description": "Drag destination viewport x in CSS pixels." },
                        "to_y": { "type": "number", "description": "Drag destination viewport y in CSS pixels." },
                        "delta_x": { "type": "number", "description": "Horizontal scroll delta in CSS pixels." },
                        "delta_y": { "type": "number", "description": "Vertical scroll delta in CSS pixels." }
                    },
                    "required": ["target_id", "tab_id", "session", "action"],
                    "additionalProperties": true
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }

    async fn resolve_ref(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        validated: &ValidatedTab,
        external: &str,
        action: PointerAction,
    ) -> Result<ResolvedRef, BrowserRefusal> {
        let entry = self
            .engine
            .store
            .resolve_ref(session, target_id, tab_id, external)?;
        let declared = ref_declares_pointer_action(&entry.actions, action);
        if entry.semantic && !declared {
            let required = if action == PointerAction::Scroll {
                "scroll or pointer"
            } else {
                "pointer"
            };
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("semantic ref {external} does not declare the {required} action"),
            ));
        }
        let cdp_session = self
            .engine
            .frame_session_for_mutation(session, target_id, tab_id, validated, &entry.frame)
            .await?;
        Ok(ResolvedRef {
            external: external.to_owned(),
            backend_node_id: entry.backend_node_id,
            frame: entry.frame,
            cdp_session,
        })
    }

    fn trusted_background_refusal(&self, validated: &ValidatedTab) -> Option<BrowserRefusal> {
        if validated.record.cdp_window_id.is_some() {
            if let Some(limitation) = self
                .engine
                .platform
                .standalone_trusted_input_background_limitation()
            {
                return Some(
                    BrowserRefusal::new(
                        BrowserRefusalCode::BrowserInputTrustUnavailable,
                        format!(
                            "{limitation}; use input_route=\"dom_event\" with refs to explicitly request synthetic full-background pointer delivery, or delivery_mode=\"foreground\" to accept that the browser window may activate"
                        ),
                    )
                    .with_detail(json!({
                        "requested_route": "trusted",
                        "limitation": limitation,
                        "alternative_route": "dom_event",
                        "alternative_requires_ref": true,
                        "alternative_delivery_mode": "foreground",
                        "trusted_delivery_attempted": false,
                    })),
                );
            }
        }
        None
    }

    async fn dom_event(
        &self,
        session: &str,
        request: &GestureRequest,
        validated: &ValidatedTab,
        origin: &ResolvedRef,
        destination: Option<&ResolvedRef>,
        action: BrowserAction,
    ) -> Result<ToolResult, BrowserRefusal> {
        let conn = &validated.conn;
        let object_id = resolve_object(conn, &origin.cdp_session, origin.backend_node_id).await?;

        if let Ok((x, y)) = ref_point(conn, &origin.cdp_session, origin.backend_node_id).await {
            self.engine
                .visualize_browser_action(
                    session,
                    validated,
                    &origin.cdp_session,
                    x,
                    y,
                    visual_kind(request.action),
                )
                .await;
        }

        let (function, arguments) = match request.action {
            PointerAction::Hover => (
                "function() { const o={bubbles:true,composed:true,view:this.ownerDocument.defaultView}; this.dispatchEvent(new PointerEvent('pointerover',o)); this.dispatchEvent(new PointerEvent('pointerenter',{...o,bubbles:false})); this.dispatchEvent(new MouseEvent('mouseover',o)); this.dispatchEvent(new MouseEvent('mouseenter',{...o,bubbles:false})); return true; }",
                json!([]),
            ),
            PointerAction::RightClick => (
                "function() { const o={bubbles:true,cancelable:true,composed:true,button:2,buttons:2,view:this.ownerDocument.defaultView}; this.dispatchEvent(new PointerEvent('pointerdown',o)); this.dispatchEvent(new MouseEvent('mousedown',o)); this.dispatchEvent(new MouseEvent('mouseup',{...o,buttons:0})); this.dispatchEvent(new PointerEvent('pointerup',{...o,buttons:0})); this.dispatchEvent(new MouseEvent('contextmenu',{...o,buttons:0})); return true; }",
                json!([]),
            ),
            PointerAction::DoubleClick => (
                "function() { const o={bubbles:true,cancelable:true,composed:true,button:0,view:this.ownerDocument.defaultView}; for (let detail=1; detail<=2; detail++) { this.dispatchEvent(new PointerEvent('pointerdown',{...o,buttons:1,detail})); this.dispatchEvent(new MouseEvent('mousedown',{...o,buttons:1,detail})); this.dispatchEvent(new MouseEvent('mouseup',{...o,buttons:0,detail})); this.dispatchEvent(new PointerEvent('pointerup',{...o,buttons:0,detail})); this.dispatchEvent(new MouseEvent('click',{...o,buttons:0,detail})); } this.dispatchEvent(new MouseEvent('dblclick',{...o,buttons:0,detail:2})); return true; }",
                json!([]),
            ),
            PointerAction::Scroll => (
                r#"async function(dx,dy) {
                    const view=this.ownerDocument.defaultView;
                    const o={deltaX:dx,deltaY:dy,bubbles:true,cancelable:true,composed:true,view};
                    this.dispatchEvent(new WheelEvent('wheel',o));
                    let n=this;
                    while (n && n !== this.ownerDocument.documentElement) {
                        const s=view.getComputedStyle(n);
                        if (/(auto|scroll)/.test(s.overflow+s.overflowX+s.overflowY)) break;
                        n=n.parentElement;
                    }
                    const target=n || this.ownerDocument.scrollingElement || this.ownerDocument.documentElement;
                    const beforeX=target.scrollLeft;
                    const beforeY=target.scrollTop;
                    target.scrollBy(dx,dy);
                    // Smooth scrolling can start after this JavaScript task returns.
                    const deadline=view.performance.now()+250;
                    while (target.scrollLeft === beforeX && target.scrollTop === beforeY) {
                        if (view.performance.now() >= deadline) return false;
                        await new Promise(resolve => view.setTimeout(resolve,25));
                    }
                    target.dispatchEvent(new Event('scroll'));
                    return true;
                }"#,
                json!([{ "value": request.delta_x }, { "value": request.delta_y }]),
            ),
            PointerAction::Drag => {
                let destination_argument = if let Some(destination) = destination {
                    let object_id = resolve_object(
                        conn,
                        &destination.cdp_session,
                        destination.backend_node_id,
                    )
                    .await?;
                    json!([{ "objectId": object_id }, { "value": Value::Null }, { "value": Value::Null }])
                } else if let Some(Location::Coordinates(x, y)) = &request.destination {
                    if origin.frame.kind != FrameKind::Main {
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserWrongTargetRefused,
                            "coordinate drag destinations are only provably in the same frame for a main-frame origin; use destination_ref for iframe or OOPIF drag",
                        ));
                    }
                    json!([{ "value": Value::Null }, { "value": x }, { "value": y }])
                } else {
                    unreachable!("drag destination validated")
                };
                (
                    "function(destination,x,y) { const doc=this.ownerDocument; const dest=destination || doc.elementFromPoint(x,y); if (!dest || dest.ownerDocument !== doc) return false; let data=null; try { data=new DataTransfer(); } catch (_) {} const common={bubbles:true,cancelable:true,composed:true}; this.dispatchEvent(new PointerEvent('pointerdown',{...common,button:0,buttons:1})); this.dispatchEvent(new MouseEvent('mousedown',{...common,button:0,buttons:1})); this.dispatchEvent(new DragEvent('dragstart',{...common,dataTransfer:data})); dest.dispatchEvent(new DragEvent('dragenter',{...common,dataTransfer:data})); dest.dispatchEvent(new DragEvent('dragover',{...common,dataTransfer:data})); dest.dispatchEvent(new DragEvent('drop',{...common,dataTransfer:data})); this.dispatchEvent(new DragEvent('dragend',{...common,dataTransfer:data})); dest.dispatchEvent(new MouseEvent('mouseup',{...common,button:0,buttons:0})); dest.dispatchEvent(new PointerEvent('pointerup',{...common,button:0,buttons:0})); return true; }",
                    destination_argument,
                )
            }
        };

        match conn
            .call(
                Some(&origin.cdp_session),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": function,
                    "arguments": arguments,
                    "returnByValue": true,
                    "awaitPromise": request.action == PointerAction::Scroll,
                }),
            )
            .await
        {
            Ok(value)
                if value.get("exceptionDetails").is_none()
                    && (!matches!(request.action, PointerAction::Scroll | PointerAction::Drag)
                        || value.pointer("/result/value").and_then(Value::as_bool)
                            != Some(false)) =>
            {
                Ok(ToolResult::text(format!(
                    "dispatched synthetic {} in {}",
                    request.action.as_str(),
                    validated.tab.tab_id
                ))
                .with_structured(self.success_json(
                    request,
                    validated,
                    origin,
                    destination,
                    None,
                    None,
                ))
                .with_action_record(delivered(action, ActualDelivery::Background)))
            }
            Ok(value) if value.get("exceptionDetails").is_some() => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!(
                    "synthetic {} raised a page-side exception and delivery was not proven",
                    request.action.as_str()
                ),
            )),
            Ok(_) if request.action == PointerAction::Drag => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the drag destination did not resolve in the origin ref's exact document",
            )),
            Ok(_) => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the synthetic scroll target did not move, so delivery was not proven",
            )),
            Err(error) => Ok(ToolResult::error(format!(
                "synthetic {} failed: {error}",
                request.action.as_str()
            ))),
        }
    }

    fn success_json(
        &self,
        request: &GestureRequest,
        validated: &ValidatedTab,
        origin: &ResolvedRef,
        destination: Option<&ResolvedRef>,
        origin_point: Option<(f64, f64)>,
        destination_point: Option<(f64, f64)>,
    ) -> Value {
        let external_ref = (!origin.external.is_empty()).then_some(origin.external.as_str());
        json!({
            "status": "ok",
            "action": request.action.as_str(),
            "route": request.route.as_str(),
            "delivery_mode": if request.foreground && request.route == InputRoute::Trusted { "foreground" } else { "background" },
            "target_id": validated.record.target_id,
            "tab_id": validated.tab.tab_id,
            "ref": external_ref,
            "frame": origin.frame.kind.as_str(),
            "destination_ref": destination.map(|value| value.external.as_str()),
            "x": origin_point.map(|point| point.0),
            "y": origin_point.map(|point| point.1),
            "to_x": destination_point.map(|point| point.0),
            "to_y": destination_point.map(|point| point.1),
            "delta_x": (request.action == PointerAction::Scroll).then_some(request.delta_x),
            "delta_y": (request.action == PointerAction::Scroll).then_some(request.delta_y),
        })
    }

    async fn trusted(
        &self,
        session: &str,
        request: &GestureRequest,
        validated: &ValidatedTab,
        origin_ref: Option<&ResolvedRef>,
        destination_ref: Option<&ResolvedRef>,
        action: BrowserAction,
    ) -> Result<ToolResult, BrowserRefusal> {
        let conn = &validated.conn;
        let cdp_session = origin_ref
            .map(|reference| reference.cdp_session.as_str())
            .unwrap_or(validated.cdp_session.as_str());
        let origin = match (&request.origin, origin_ref) {
            (Location::Coordinates(x, y), None) => (*x, *y),
            (Location::Ref(_), Some(reference)) => {
                trusted_ref_point(conn, &reference.cdp_session, reference.backend_node_id).await?
            }
            _ => unreachable!("origin resolution matches request"),
        };
        let destination = match (&request.destination, destination_ref) {
            (Some(Location::Coordinates(x, y)), None) => Some((*x, *y)),
            (Some(Location::Ref(_)), Some(reference)) => Some(
                trusted_ref_point(conn, &reference.cdp_session, reference.backend_node_id).await?,
            ),
            (None, None) => None,
            _ => unreachable!("destination resolution matches request"),
        };
        // Scrolling the destination ref into view can move the origin, so
        // prove the origin again where it now is, without scrolling.
        let origin = match (origin_ref, destination_ref) {
            (Some(reference), Some(_)) => {
                trusted_ref_point_in_place(conn, &reference.cdp_session, reference.backend_node_id)
                    .await?
            }
            _ => origin,
        };

        self.engine
            .visualize_browser_action(
                session,
                validated,
                cdp_session,
                origin.0,
                origin.1,
                visual_kind(request.action),
            )
            .await;

        if let Err(error) = conn
            .call(
                Some(cdp_session),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!("the target tab could not enter CDP focus emulation: {error}"),
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        let rechecks = [
            origin_ref.map(|reference| (reference, origin)),
            destination_ref.zip(destination),
        ];
        for (reference, point) in rechecks.into_iter().flatten() {
            if let Err(refusal) = confirm_ref_point(
                conn,
                &reference.cdp_session,
                reference.backend_node_id,
                point,
            )
            .await
            {
                return Err(refuse_in_focus_emulation(conn, cdp_session, refusal).await);
            }
        }

        let delivery = self
            .dispatch_trusted(conn, cdp_session, request, origin, destination)
            .await;
        let cleanup = conn
            .call(
                Some(cdp_session),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": false }),
            )
            .await;
        if let Err(error) = delivery {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted {} failed ({error}); no synthetic fallback was attempted",
                    request.action.as_str()
                ),
            ));
        }
        if let Err(error) = cleanup {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted {} was acknowledged but focus emulation could not be restored ({error}); delivery is unknown and must not be retried automatically",
                    request.action.as_str()
                ),
            )
            .with_detail(json!({ "delivery": "unknown", "retryable": false })));
        }

        let synthetic_origin = ResolvedRef {
            external: match &request.origin {
                Location::Ref(reference) => reference.clone(),
                Location::Coordinates(_, _) => String::new(),
            },
            backend_node_id: origin_ref.map_or(0, |reference| reference.backend_node_id),
            frame: origin_ref
                .map(|reference| reference.frame.clone())
                .unwrap_or_else(FrameRef::main_unproven),
            cdp_session: cdp_session.to_owned(),
        };
        let delivery = if request.foreground {
            ActualDelivery::Foreground
        } else {
            ActualDelivery::Background
        };
        Ok(ToolResult::text(format!(
            "dispatched trusted {} in {}",
            request.action.as_str(),
            validated.tab.tab_id
        ))
        .with_structured(self.success_json(
            request,
            validated,
            &synthetic_origin,
            destination_ref,
            Some(origin),
            destination,
        ))
        .with_action_record(delivered(action, delivery)))
    }

    async fn dispatch_trusted(
        &self,
        conn: &CdpConnection,
        cdp_session: &str,
        request: &GestureRequest,
        origin: (f64, f64),
        destination: Option<(f64, f64)>,
    ) -> anyhow::Result<()> {
        let call = |params: Value| conn.call(Some(cdp_session), "Input.dispatchMouseEvent", params);
        match request.action {
            PointerAction::Hover => {
                call(
                    json!({ "type": "mouseMoved", "x": origin.0, "y": origin.1, "button": "none" }),
                )
                .await?;
            }
            PointerAction::RightClick => {
                for kind in ["mousePressed", "mouseReleased"] {
                    call(json!({ "type": kind, "x": origin.0, "y": origin.1, "button": "right", "clickCount": 1 })).await?;
                }
            }
            PointerAction::DoubleClick => {
                for click_count in [1, 2] {
                    for kind in ["mousePressed", "mouseReleased"] {
                        call(json!({ "type": kind, "x": origin.0, "y": origin.1, "button": "left", "clickCount": click_count })).await?;
                    }
                }
            }
            PointerAction::Scroll => {
                call(json!({ "type": "mouseWheel", "x": origin.0, "y": origin.1, "deltaX": request.delta_x, "deltaY": request.delta_y })).await?;
            }
            PointerAction::Drag => {
                let destination = destination.expect("drag destination validated");
                call(
                    json!({ "type": "mouseMoved", "x": origin.0, "y": origin.1, "button": "none" }),
                )
                .await?;
                call(json!({ "type": "mousePressed", "x": origin.0, "y": origin.1, "button": "left", "buttons": 1, "clickCount": 1 })).await?;
                for step in 1..=8 {
                    let progress = f64::from(step) / 8.0;
                    let x = origin.0 + (destination.0 - origin.0) * progress;
                    let y = origin.1 + (destination.1 - origin.1) * progress;
                    call(json!({ "type": "mouseMoved", "x": x, "y": y, "button": "left", "buttons": 1 })).await?;
                }
                call(json!({ "type": "mouseReleased", "x": destination.0, "y": destination.1, "button": "left", "buttons": 0, "clickCount": 1 })).await?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for BrowserPointerTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "browser_bound_input" {
            browser_resource_ownership(&self.engine, args).await
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
        if adapter_id == "browser_bound_input" {
            browser_protected_resource_scope(&self.engine, args, "browser_pointer").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let action = if args["action"] == REVEAL_LINK_ACTION {
            BrowserAction::reveal_link()
        } else {
            BrowserAction::pointer(&args)
        };
        action.finish(self.run(args, action).await)
    }
}

// jevdrive fork: drawing. A canvas (Excalidraw, Figma) has no elements to press: it takes a tool key, a
// drag and typed text. One call per shape keeps them together, in this tab only, without the window in front.
const DRAW_ACTION: &str = "draw";
const DRAW_MAX_STEPS: usize = 200;
const DRAG_MAX_POINTS: usize = 400;
/// Whether typed text has a text box to go to. Without one the page would take the letters as shortcuts.
const TEXT_BOX_FOCUSED: &str = "(() => { let e = document.activeElement; while (e && e.shadowRoot && e.shadowRoot.activeElement) e = e.shadowRoot.activeElement; return !!e && (e.isContentEditable || /^(TEXTAREA|IFRAME)$/.test(e.tagName) || (e.tagName === 'INPUT' && !/^(button|checkbox|color|file|image|radio|range|reset|submit)$/.test(e.type))); })()";

/// A color or tool button pressed on the way keeps the keyboard focus, and Excalidraw then ignores its shortcuts
/// ("make it red", then "add a box": the box's key was lost). A text box or the canvas itself keeps the focus.
const RELEASE_CONTROL: &str = "(() => { const e = document.activeElement; if (e && e.matches('button,a[href],select,summary,[role=button],[role=radio],[role=checkbox],[role=tab],[role=menuitem],input[type=button],input[type=checkbox],input[type=color],input[type=radio],input[type=range]')) e.blur(); })()";

/// Resolves once the page has rendered what the last step changed. A drag sent right after a tool key reached
/// Excalidraw before the tool had switched, and drew nothing. The timer is for a tab that renders no frames.
const NEXT_RENDER: &str = "new Promise(r => { requestAnimationFrame(() => requestAnimationFrame(() => r(true))); setTimeout(() => r(false), 150); })";

#[derive(Debug, PartialEq)]
enum DrawStep {
    Key(Value),
    Text(String),
    Click((f64, f64), u32),
    Drag(Vec<(f64, f64)>),
}

fn draw_key(name: &str) -> Option<Value> {
    // A page shortcut with Command ("cmd+a"): a letter that types nothing.
    if let Some(letter) = name.to_ascii_lowercase().strip_prefix("cmd+") {
        if !matches!(letter.as_bytes(), [b'a'..=b'z']) {
            return None;
        }
        let mut key = draw_key(letter)?;
        let fields = key.as_object_mut()?;
        fields.remove("text");
        fields.remove("unmodifiedText");
        fields.insert("modifiers".into(), json!(4));
        return Some(key);
    }
    let named = |key: &str, code: u32| json!({ "key": key, "code": key, "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code });
    Some(match name.to_ascii_lowercase().as_str() {
        "escape" | "esc" => named("Escape", 27),
        "enter" | "return" => named("Enter", 13),
        "backspace" => named("Backspace", 8),
        "delete" => named("Delete", 46),
        "tab" => named("Tab", 9),
        "arrowleft" => named("ArrowLeft", 37),
        "arrowup" => named("ArrowUp", 38),
        "arrowright" => named("ArrowRight", 39),
        "arrowdown" => named("ArrowDown", 40),
        _ => {
            let mut chars = name.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            let upper = c.to_ascii_uppercase();
            let code = match upper {
                'A'..='Z' => format!("Key{upper}"),
                '0'..='9' => format!("Digit{upper}"),
                _ => String::new(),
            };
            let virtual_key = if code.is_empty() { 0 } else { upper as u32 };
            json!({ "key": name, "code": code, "text": name, "unmodifiedText": name,
                "windowsVirtualKeyCode": virtual_key, "nativeVirtualKeyCode": virtual_key })
        }
    })
}

/// Every step is checked before the first one is sent.
fn parse_draw(args: &Value) -> Result<Vec<DrawStep>, String> {
    let point = |value: &Value| match value.as_array().map(Vec::as_slice) {
        Some([x, y]) => x
            .as_f64()
            .zip(y.as_f64())
            .filter(|(x, y)| *x >= 0.0 && *y >= 0.0),
        _ => None,
    };
    let steps = args["steps"]
        .as_array()
        .filter(|s| !s.is_empty() && s.len() <= DRAW_MAX_STEPS);
    let steps = steps.ok_or(format!("draw needs 1 to {DRAW_MAX_STEPS} steps"))?;
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let bad = || {
                format!(
                    "step {index} is not a valid key, text, click, double_click or drag: {step}"
                )
            };
            let (kind, value) = match step.as_object().map(|o| (o.len(), o.iter().next())) {
                Some((1, Some(entry))) => entry,
                _ => return Err(bad()),
            };
            match kind.as_str() {
                "key" => value.as_str().and_then(draw_key).map(DrawStep::Key),
                "text" => value
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(|t| DrawStep::Text(t.to_owned())),
                "click" => point(value).map(|p| DrawStep::Click(p, 1)),
                "double_click" => point(value).map(|p| DrawStep::Click(p, 2)),
                "drag" => value
                    .as_array()
                    .filter(|p| (2..=DRAG_MAX_POINTS).contains(&p.len()))
                    .and_then(|p| p.iter().map(point).collect::<Option<Vec<_>>>())
                    .map(DrawStep::Drag),
                _ => None,
            }
            .ok_or_else(bad)
        })
        .collect()
}

async fn draw_step(conn: &CdpConnection, cdp: &str, step: &DrawStep) -> anyhow::Result<()> {
    let mouse = |kind: &str, (x, y): (f64, f64), buttons: u32, count: u32| {
        conn.call(
            Some(cdp),
            "Input.dispatchMouseEvent",
            json!({ "type": kind, "x": x, "y": y, "buttons": buttons, "clickCount": count,
                // A mouse's pressure while pressed: pen tools read it for the line's width.
                "force": if buttons == 0 { 0.0 } else { 0.5 },
                "button": if kind == "mouseMoved" && buttons == 0 { "none" } else { "left" } }),
        )
    };
    match step {
        DrawStep::Key(key) => {
            conn.call(
                Some(cdp),
                "Runtime.evaluate",
                json!({ "expression": RELEASE_CONTROL }),
            )
            .await?;
            for kind in ["keyDown", "keyUp"] {
                let mut event = key.clone();
                event["type"] = json!(kind);
                // Chrome on macOS doesn't turn a sent Command+A into "select all" in a text box. Left unhandled,
                // the key went on to the menu bar and opened About This Mac.
                if kind == "keyDown" && key["code"] == "KeyA" && key["modifiers"] == 4 {
                    event["commands"] = json!(["selectAll"]);
                }
                conn.call(Some(cdp), "Input.dispatchKeyEvent", event)
                    .await?;
            }
        }
        DrawStep::Text(text) => {
            // The box a click opened appears on the page's next render.
            let deadline = std::time::Instant::now() + Duration::from_millis(600);
            loop {
                let focused = conn
                    .call(
                        Some(cdp),
                        "Runtime.evaluate",
                        json!({ "expression": TEXT_BOX_FOCUSED, "returnByValue": true }),
                    )
                    .await?;
                if focused["result"]["value"] == true {
                    break;
                }
                if std::time::Instant::now() > deadline {
                    anyhow::bail!("no text box has the focus, so the text was not typed");
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            conn.call(Some(cdp), "Input.insertText", json!({ "text": text }))
                .await?;
        }
        DrawStep::Click(at, times) => {
            mouse("mouseMoved", *at, 0, 0).await?;
            for count in 1..=*times {
                mouse("mousePressed", *at, 1, count).await?;
                mouse("mouseReleased", *at, 0, count).await?;
            }
        }
        DrawStep::Drag(points) => {
            let (first, last) = (points[0], points[points.len() - 1]);
            mouse("mouseMoved", first, 0, 0).await?;
            mouse("mousePressed", first, 1, 1).await?;
            let mut moved = Ok(());
            for pair in points.windows(2) {
                // A straight drag still moves in steps: apps start a drag only after some movement.
                let parts = if points.len() == 2 { 8 } else { 2 };
                for part in 1..=parts {
                    let t = f64::from(part) / f64::from(parts);
                    let at = (
                        pair[0].0 + (pair[1].0 - pair[0].0) * t,
                        pair[0].1 + (pair[1].1 - pair[0].1) * t,
                    );
                    if moved.is_ok() {
                        moved = mouse("mouseMoved", at, 1, 0).await.map(|_| ());
                    }
                }
            }
            // Always let go, even when a move failed: a held button would drag whatever comes next.
            mouse("mouseReleased", last, 0, 1).await?;
            moved?;
        }
    }
    Ok(())
}

impl BrowserPointerTool {
    async fn draw(
        &self,
        args: &Value,
        session: &str,
        target_id: &str,
        tab_id: &str,
        action: BrowserAction,
    ) -> Result<ToolResult, BrowserRefusal> {
        let steps = match parse_draw(args) {
            Ok(steps) => steps,
            Err(error) => return Ok(ToolResult::error(error)),
        };
        let _mutation = self
            .engine
            .lock_mutation(session, target_id, tab_id)
            .await?;
        let validated = self
            .engine
            .revalidate_for_mutation(session, target_id, Some(tab_id))
            .await?;
        if let Some(refusal) = self.trusted_background_refusal(&validated) {
            return Err(refusal);
        }
        let (conn, cdp) = (&validated.conn, validated.cdp_session.as_str());
        let focus = |enabled: bool| {
            conn.call(
                Some(cdp),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": enabled }),
            )
        };
        focus(true).await.map_err(|error| {
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!("the target tab could not enter CDP focus emulation: {error}"),
            )
        })?;
        let mut done = 0;
        let mut failed = None;
        for step in &steps {
            if let Err(error) = draw_step(conn, cdp, step).await {
                failed = Some(error);
                break;
            }
            // Best effort: a step that navigated has no page left to wait for.
            let _ = conn
                .call(
                    Some(cdp),
                    "Runtime.evaluate",
                    json!({ "expression": NEXT_RENDER, "awaitPromise": true }),
                )
                .await;
            done += 1;
        }
        let _ = focus(false).await;
        match failed {
            None => Ok(ToolResult::text(format!("drew {done} step(s) in {tab_id}"))
                .with_structured(json!({ "status": "ok", "steps_done": done }))
                .with_action_record(delivered(action, ActualDelivery::Background))),
            Some(error) => Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputIncomplete,
                format!("stopped at step {done} of {}: {error}", steps.len()),
            )
            .with_detail(json!({ "steps_done": done, "retryable": false }))),
        }
    }

    async fn run(&self, args: Value, action: BrowserAction) -> Result<ToolResult, BrowserRefusal> {
        let target_id = match args.require_str("target_id") {
            Ok(value) => value,
            Err(error) => return Ok(error),
        };
        let tab_id = match args.require_str("tab_id") {
            Ok(value) => value,
            Err(error) => return Ok(error),
        };
        let session = match explicit_session(&args) {
            Ok(value) => value,
            Err(error) => return Ok(error),
        };
        if args["action"] == DRAW_ACTION {
            return self
                .draw(&args, &session, &target_id, &tab_id, action)
                .await;
        }
        let request = match parse_request(&args) {
            Ok(value) => value,
            Err(error) => return Ok(ToolResult::error(error)),
        };

        let _mutation = self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await?;
        let validated = self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await?;

        let request = match request {
            PointerRequest::Gesture(request) => request,
            PointerRequest::RevealLink { name, href } => {
                // Answered like every other action (ActionResult): clients built against the stable
                // contract reject any other success shape. A link that is not unique is a no-op.
                let result = BrowserEngine::reveal_link(&validated, name, href).await?;
                let (message, record) = if result["revealed"] == true {
                    (
                        "scrolled to the link",
                        delivered(action, ActualDelivery::Background),
                    )
                } else {
                    (
                        "no unique rendered link matched",
                        action
                            .record(ActionEffect::SuspectedNoop)
                            .build()
                            .expect("a reveal_link no-op record satisfies the stable contract"),
                    )
                };
                return Ok(ToolResult::text(message).with_action_record(record));
            }
        };
        if request.route == InputRoute::Trusted && !request.foreground {
            if let Some(refusal) = self.trusted_background_refusal(&validated) {
                return Err(refusal);
            }
        }

        let origin_ref = match &request.origin {
            Location::Ref(external) => Some(
                self.resolve_ref(
                    &session,
                    &target_id,
                    &tab_id,
                    &validated,
                    external,
                    request.action,
                )
                .await?,
            ),
            Location::Coordinates(_, _) => None,
        };
        let destination_ref = match &request.destination {
            Some(Location::Ref(external)) => Some(
                self.resolve_ref(
                    &session,
                    &target_id,
                    &tab_id,
                    &validated,
                    external,
                    request.action,
                )
                .await?,
            ),
            _ => None,
        };

        if let (Some(origin), Some(destination)) = (&origin_ref, &destination_ref) {
            if !same_exact_frame(&origin.frame, &destination.frame)
                || origin.cdp_session != destination.cdp_session
            {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "drag origin and destination refs must belong to the exact same live frame",
                ));
            }
        }
        if request.action == PointerAction::Drag
            && origin_ref.is_none()
            && destination_ref.is_some()
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "a coordinate drag origin cannot prove it shares a frame with destination_ref; use two refs or two coordinate pairs",
            ));
        }
        if request.action == PointerAction::Drag
            && matches!(&request.destination, Some(Location::Coordinates(_, _)))
            && origin_ref
                .as_ref()
                .is_some_and(|reference| reference.frame.kind != FrameKind::Main)
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "a viewport-coordinate drag destination is only in the same provable frame as a main-frame ref; use destination_ref for iframe or OOPIF drag",
            ));
        }

        match request.route {
            InputRoute::DomEvent => {
                self.dom_event(
                    &session,
                    &request,
                    &validated,
                    origin_ref.as_ref().expect("dom route requires ref"),
                    destination_ref.as_ref(),
                    action,
                )
                .await
            }
            InputRoute::Trusted => {
                self.trusted(
                    &session,
                    &request,
                    &validated,
                    origin_ref.as_ref(),
                    destination_ref.as_ref(),
                    action,
                )
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_action_and_coordinate_origin() {
        for action in ["hover", "right_click", "double_click"] {
            let args = json!({ "action": action, "x": 12.5, "y": 8 });
            let parsed = parse_request(&args).unwrap();
            assert!(matches!(
                parsed,
                PointerRequest::Gesture(GestureRequest {
                    origin: Location::Coordinates(12.5, 8.0),
                    route: InputRoute::Trusted,
                    ..
                })
            ));
        }
    }

    #[test]
    fn dom_event_requires_a_ref() {
        let error = parse_request(&json!({
            "action": "hover",
            "input_route": "dom_event",
            "x": 1,
            "y": 2,
        }))
        .unwrap_err();
        assert!(error.contains("requires a ref"), "{error}");
    }

    #[test]
    fn drag_requires_exactly_one_destination_shape() {
        assert!(parse_request(&json!({ "action": "drag", "ref": "p1:0" }))
            .unwrap_err()
            .contains("requires destination"));
        assert!(parse_request(&json!({
            "action": "drag",
            "ref": "p1:0",
            "destination_ref": "p1:1",
            "to_x": 3,
            "to_y": 4,
        }))
        .unwrap_err()
        .contains("not both"));
    }

    #[test]
    fn scroll_requires_a_nonzero_finite_delta() {
        assert!(parse_request(&json!({ "action": "scroll", "ref": "p1:0" }))
            .unwrap_err()
            .contains("non-zero"));
        let args = json!({ "action": "scroll", "ref": "p1:0", "delta_y": 240 });
        let parsed = parse_request(&args).unwrap();
        assert!(matches!(
            parsed,
            PointerRequest::Gesture(GestureRequest { delta_y: 240.0, .. })
        ));
    }

    #[test]
    fn reveal_link_requires_exact_nonempty_strings_without_a_location() {
        let args = json!({
            "action": "reveal_link",
            "name": "Link",
            "href": "https://example.com/path",
        });
        assert_eq!(
            parse_request(&args).unwrap(),
            PointerRequest::RevealLink {
                name: "Link",
                href: "https://example.com/path",
            }
        );
        for field in ["name", "href"] {
            let expected = format!("action=reveal_link requires a non-empty string: {field}");
            let mut invalid = args.clone();
            invalid.as_object_mut().unwrap().remove(field);
            assert_eq!(parse_request(&invalid).unwrap_err(), expected);
            for value in [json!(""), json!(42), Value::Null] {
                invalid[field] = value;
                assert_eq!(parse_request(&invalid).unwrap_err(), expected);
            }
        }
    }

    #[test]
    fn draw_checks_every_step_before_sending_any() {
        let ok = parse_draw(&json!({ "steps": [
            { "key": "r" }, { "drag": [[1, 2], [3, 4]] }, { "double_click": [5, 6] }, { "text": "Hi" }, { "key": "Escape" }
        ] }))
        .unwrap();
        assert_eq!(ok.len(), 5);
        let all = draw_key("cmd+a").unwrap();
        assert_eq!(
            (&all["key"], &all["modifiers"], all.get("text")),
            (&json!("a"), &json!(4), None)
        );
        assert_eq!(ok[1], DrawStep::Drag(vec![(1.0, 2.0), (3.0, 4.0)]));
        for bad in [
            json!([]),
            json!([{ "key": "r" }, { "drag": [[1, 2]] }]),
            json!([{ "key": "F13" }]),
            json!([{ "key": "cmd+enter" }]),
            json!([{ "click": [-1, 2] }]),
            json!([{ "click": [1, 2], "key": "r" }]),
            json!([{ "text": "" }]),
        ] {
            assert!(parse_draw(&json!({ "steps": bad })).is_err(), "{bad}");
        }
    }

    #[test]
    fn scroll_capability_does_not_authorize_other_pointer_actions() {
        let scroll_only = [BrowserActionKind::Scroll];
        assert!(ref_declares_pointer_action(
            &scroll_only,
            PointerAction::Scroll
        ));
        for action in [
            PointerAction::Hover,
            PointerAction::RightClick,
            PointerAction::DoubleClick,
            PointerAction::Drag,
        ] {
            assert!(!ref_declares_pointer_action(&scroll_only, action));
        }

        let pointer = [BrowserActionKind::Pointer];
        assert!(ref_declares_pointer_action(&pointer, PointerAction::Scroll));
        assert!(ref_declares_pointer_action(
            &pointer,
            PointerAction::RightClick
        ));
    }

    #[test]
    fn exact_frame_comparison_includes_document_identity() {
        let first = FrameRef::main_unproven();
        let second = FrameRef::main_unproven();
        assert!(same_exact_frame(&first, &second));

        let navigated = FrameRef {
            kind: FrameKind::Main,
            oopif_target_id: None,
            identity: Some(super::super::store::FrameIdentity {
                frame_id: "main".into(),
                loader_id: "new-loader".into(),
            }),
        };
        assert!(!same_exact_frame(&first, &navigated));
    }
}
