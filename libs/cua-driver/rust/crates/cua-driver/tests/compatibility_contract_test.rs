// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Compatibility lock for selected stable CLI and MCP fields from 0.12.6.

use cua_driver_testkit::RawDriver;
use serde_json::{json, Value};

const MCP_FIXTURE: &str = include_str!("../../../../compat-fixtures/mcp.json");

#[test]
fn released_mcp_initialize_tools_list_and_error_fields_remain_compatible() {
    let fixture: Value = serde_json::from_str(MCP_FIXTURE).expect("valid MCP fixture");
    let Some(mut driver) = RawDriver::spawn() else {
        panic!("compatibility test requires the built cua-driver binary");
    };
    assert_mcp_contract(&mut driver, &fixture);
}

#[cfg(not(target_os = "macos"))]
#[test]
fn direct_mcp_runtime_matches_the_released_protocol_contract() {
    let fixture: Value = serde_json::from_str(MCP_FIXTURE).expect("valid MCP fixture");
    let Some(mut driver) = RawDriver::spawn_direct() else {
        panic!("compatibility test requires the built cua-driver binary");
    };
    assert_mcp_contract(&mut driver, &fixture);
}

#[cfg(target_os = "macos")]
#[test]
fn explicit_direct_mcp_is_read_only_for_permissions_and_refuses_overlay_tools() {
    let Some(mut driver) = RawDriver::spawn_explicit_direct() else {
        panic!("compatibility test requires the built cua-driver binary");
    };

    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    }));
    driver.recv();

    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "set_agent_cursor_enabled",
            "arguments": {"enabled": true, "session": "explicit-direct"}
        }
    }));
    let overlay = driver.recv();
    assert_eq!(overlay["result"]["isError"], true, "{overlay:?}");
    assert_eq!(
        overlay["result"]["structuredContent"]["refusal"]["code"], "facility_unavailable",
        "{overlay:?}"
    );

    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "check_permissions",
            "arguments": {"prompt": true}
        }
    }));
    let permissions = driver.recv();
    assert_ne!(permissions["result"]["isError"], true, "{permissions:?}");
    assert_eq!(
        permissions["result"]["structuredContent"]["direct_capture_status"], "not_checked",
        "{permissions:?}"
    );
    assert_eq!(
        permissions["result"]["structuredContent"]["source"]["attribution"], "host",
        "{permissions:?}"
    );
    assert_eq!(
        permissions["result"]["structuredContent"]["source"]["direct_runtime"], true,
        "{permissions:?}"
    );
}

fn assert_mcp_contract(driver: &mut RawDriver, fixture: &Value) {
    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "clientInfo": {"name": "compatibility-test", "version": "0"}
        }
    }));
    let initialize = driver.recv();
    let expected_initialize = &fixture["initialize"];
    assert_eq!(initialize["jsonrpc"], expected_initialize["jsonrpc"]);
    assert_eq!(
        initialize["result"]["protocolVersion"],
        expected_initialize["protocol_version"]
    );
    assert_eq!(
        initialize["result"]["serverInfo"]["name"],
        expected_initialize["server_name"]
    );
    semver::Version::parse(
        initialize["result"]["serverInfo"]["version"]
            .as_str()
            .expect("server version string"),
    )
    .expect("server version remains semantic version");
    for capability in expected_initialize["capability_keys"]
        .as_array()
        .expect("capability keys")
    {
        let capability = capability.as_str().expect("capability string");
        assert!(
            initialize["result"]["capabilities"]
                .get(capability)
                .is_some(),
            "initialize no longer advertises {capability}"
        );
    }

    // A notification gets no response: the next message read must answer the
    // following request, not the notification.
    driver.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    driver.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let tools_list = driver.recv();
    assert_eq!(
        tools_list["id"], 2,
        "notifications/initialized must not produce a response: {tools_list:?}"
    );
    let expected_tools = &fixture["tools_list"];
    assert_eq!(
        tools_list["result"]["schema_version"],
        expected_tools["schema_version"]
    );
    assert_eq!(
        tools_list["result"]["capability_version"],
        expected_tools["capability_version"]
    );
    let tools = tools_list["result"]["tools"]
        .as_array()
        .expect("tools/list tools array");
    for name in expected_tools["required_tools"]
        .as_array()
        .expect("required tools")
    {
        assert!(
            tools.iter().any(|tool| tool["name"] == *name),
            "tools/list no longer contains {name}"
        );
    }
    for (name, fields) in expected_tools["selected_tool_fields"]
        .as_object()
        .expect("selected tool fields")
    {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name.as_str())
            .unwrap_or_else(|| panic!("tools/list no longer contains {name}"));
        for field in fields.as_array().expect("tool fields") {
            let field = field.as_str().expect("tool field string");
            assert!(tool.get(field).is_some(), "{name} no longer has {field}");
        }
        assert_eq!(tool["inputSchema"]["type"], "object");
    }

    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "compatibility/unknown"
    }));
    let error = driver.recv();
    assert_eq!(
        error["error"]["code"],
        fixture["unknown_method_error"]["code"]
    );
    assert_eq!(
        error["error"]["message"],
        fixture["unknown_method_error"]["message"]
    );

    driver.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {"name": "compatibility_unknown_tool", "arguments": {}}
    }));
    let tool_call = driver.recv();
    assert_eq!(tool_call["jsonrpc"], "2.0");
    for field in fixture["tool_call"]["required_result_fields"]
        .as_array()
        .expect("tool result field fixture")
    {
        let field = field.as_str().expect("tool result field string");
        assert!(
            tool_call["result"].get(field).is_some(),
            "tools/call result no longer contains {field}"
        );
    }

    // Clients and gateway watchdogs send `ping` as a liveness probe and treat
    // an error answer as a dead child, so it must return an empty result with
    // or without `params` (#4001).
    for (id, ping) in [
        (5, json!({"jsonrpc": "2.0", "id": 5, "method": "ping"})),
        (
            6,
            json!({"jsonrpc": "2.0", "id": 6, "method": "ping", "params": {}}),
        ),
    ] {
        driver.send(&ping);
        let pong = driver.recv();
        assert_eq!(
            pong,
            json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "ping must answer with an empty result"
        );
    }
}
