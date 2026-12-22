// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Poltergeist's command line: the daemon, its macOS permissions, one-shot tool calls and the MCP proxy.
//! Cua Driver's other commands (updates, skills, extensions, recording, history, telemetry, VNC, cursor
//! themes, client setup) are not in this fork: jevdrive setup installs and updates it.

use std::process;

pub enum Command {
    Mcp { socket: Option<String>, grants: Vec<String>, text_only: bool, live: Option<crate::live::Grant>, legacy: bool },
    ListTools,
    Describe(String),
    Call {
        tool: String,
        json_args: Option<serde_json::Value>,
        screenshot_out_file: Option<String>,
        text: bool,
        socket: Option<String>,
    },
    Serve {
        socket: Option<String>,
        pid_file: Option<String>,
        permission_mode: Option<String>,
        dangerously_bypass_approvals: bool,
        capability_manifest: Option<String>,
        approve_capability_manifest: bool,
        no_permissions_gate: bool,
        no_automation_prompts: bool,
        grants: Vec<String>,
    },
    Stop { socket: Option<String>, expected_pid: Option<u32> },
    Status { socket: Option<String>, pid_file: Option<String> },
    Sessions { json: bool, socket: Option<String> },
    Permissions { subcommand: String, json: bool },
}

/// The `serve` options a restarted daemon must get again.
#[derive(Default)]
pub struct DaemonLaunchState {
    pub permission_mode: Option<String>,
    pub dangerously_bypass_approvals: bool,
    pub capability_manifest: Option<String>,
    pub approve_capability_manifest: bool,
    pub no_permissions_gate: bool,
    pub no_automation_prompts: bool,
    pub grants: Vec<String>,
}

const VALUE_FLAGS: &[&str] = &[
    "--screenshot-out-file", "--socket", "--permission-mode", "--grant", "--capability-manifest", "--pid-file",
    "--expected-pid", "--host-bundle-id", "--pid", "--cursor-theme", "--cursor-reduced-motion", "--glide-ms",
    "--dwell-ms", "--idle-hide-ms",
];

const USAGE: &str = "Usage: poltergeist-driver <command> [options]

  serve [--grant existing-profile] [--socket PATH]   run the daemon (jevdrive starts it for you)
  stop | status [--socket PATH]                      stop it, or see whether it is running
  permissions status|grant [--json]                  see or give the macOS permissions it needs
  sessions [--json]                                  live sessions of the daemon
  list-tools                                         the tools it offers
  describe <tool>                                    one tool's description and arguments
  call <tool> '<json>' [--text]                      one tool call
  mcp [--grant existing-profile] [--legacy-mcp]      MCP server over stdio

Installed and updated by `jevdrive setup`. A fork of Cua Driver (https://github.com/trycua/cua).";

/// Whether this command keeps running (its output pipe closing is not a clean end).
pub fn is_long_lived_transport_command(args: &[String]) -> bool {
    matches!(positional_args(args).first().copied(), None | Some("mcp" | "serve"))
}

pub fn parse_command() -> Command {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let fail = |message: String| -> ! {
        eprintln!("{message}\n\n{USAGE}");
        process::exit(64);
    };
    if has("--version") || has("-V") {
        println!("poltergeist-driver (Cua Driver {})", env!("CARGO_PKG_VERSION"));
        process::exit(0);
    }
    if has("--help") || has("-h") {
        println!("{USAGE}");
        process::exit(0);
    }
    if let Some(live) = parse_live(&args) {
        match live {
            Ok(grant) => return Command::Mcp { socket: None, grants: Vec::new(), text_only: false, live: Some(grant), legacy: false },
            Err(error) => fail(error.unwrap_or_default()),
        }
    }
    let socket = flag_value(&args, "--socket");
    let grants = flag_values(&args, "--grant");
    if has("--embedded") {
        std::env::set_var(cua_driver_core::EMBEDDED_ENV, "1");
    }
    if let Some(id) = flag_value(&args, "--host-bundle-id") {
        std::env::set_var(cua_driver_core::HOST_BUNDLE_ID_ENV, id);
    }
    // The daemon reads an inherited stdin pipe and shuts down on EOF (embedded hosts only).
    if has("--parent-liveness-stdio") {
        std::env::set_var(cua_driver_core::PARENT_LIVENESS_STDIN_ENV, "1");
    }
    let positionals = positional_args(&args);
    let expected_pid = parse_expected_stop_pid(&args, positionals.first().copied());
    let mut pos = positionals.into_iter();
    let mcp = || Command::Mcp {
        socket: socket.clone(),
        grants: grants.clone(),
        text_only: has("--text-only"),
        live: has("--foreground").then_some(crate::live::Grant { pid: None, foreground: true }),
        legacy: has("--legacy-mcp"),
    };
    match pos.next() {
        None => {
            use std::io::IsTerminal as _;
            if std::io::stdin().is_terminal() {
                println!("{USAGE}");
                process::exit(0);
            }
            mcp()
        }
        Some("mcp") => mcp(),
        Some("list-tools") => Command::ListTools,
        Some("describe") => Command::Describe(pos.next().unwrap_or("").to_owned()),
        Some("serve") => Command::Serve {
            socket,
            pid_file: flag_value(&args, "--pid-file"),
            permission_mode: flag_value(&args, "--permission-mode"),
            dangerously_bypass_approvals: has("--dangerously-bypass-approvals"),
            capability_manifest: flag_value(&args, "--capability-manifest"),
            approve_capability_manifest: has("--approve-capability-manifest"),
            no_permissions_gate: has("--no-permissions-gate"),
            no_automation_prompts: has("--no-automation-prompts"),
            grants,
        },
        Some("stop") => Command::Stop { socket, expected_pid },
        Some("status") => Command::Status { socket, pid_file: flag_value(&args, "--pid-file") },
        Some("sessions") => Command::Sessions { json: has("--json"), socket },
        Some("permissions") => Command::Permissions { subcommand: pos.next().unwrap_or("status").to_owned(), json: has("--json") },
        Some("call") => {
            let tool = pos.next().unwrap_or("").to_owned();
            let json_args = match pos.next() {
                Some(text) => match serde_json::from_str(text) {
                    Ok(value) => Some(value),
                    Err(error) => fail(format!("the arguments of `call {tool}` are not JSON: {error}\n  received: {text}")),
                },
                None => read_stdin_json(),
            };
            Command::Call { tool, json_args, screenshot_out_file: flag_value(&args, "--screenshot-out-file"), text: has("--text"), socket }
        }
        Some(other) => fail(format!("unknown command: {other}")),
    }
}

fn positional_args(args: &[String]) -> Vec<&str> {
    let mut positionals = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if VALUE_FLAGS.contains(&arg) {
            index += 2;
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            positionals.push(arg);
            index += 1;
        }
    }
    positionals
}

// Each of these would silently change what the live engine authorizes or
// returns, so it is refused rather than ignored.
fn live_refusal(flag: &str) -> String {
    match flag {
        "--socket" => "--socket is unavailable: live mode owns its runtime".into(),
        "--text-only" => "--text-only is unavailable: live mode returns window images".into(),
        other => format!("{other} is not a live option"),
    }
}

/// `cua-driver mcp --pid PID [--foreground] [--direct]`, or the earlier
/// spellings `mcp --live --pid PID` and `live --pid PID`. None for every
/// command line without `--pid`, so `mcp` parses as before. `Err(None)`
/// asks for help.
fn parse_live(args: &[String]) -> Option<Result<crate::live::Grant, Option<String>>> {
    let (mcp, rest): (bool, Vec<&str>) = match args.split_first() {
        Some((first, rest)) if first == "live" => {
            (false, rest.iter().map(String::as_str).collect())
        }
        _ if args.iter().any(|a| a == "--pid") => {
            let at = args.iter().position(|a| a == "mcp")?;
            let rest = args.iter().enumerate().filter(|(i, _)| *i != at);
            (true, rest.map(|(_, a)| a.as_str()).collect())
        }
        _ => return None,
    };
    let fail = |message: String| Some(Err(Some(message)));
    let (mut pid, mut foreground, mut seen) = (None, false, Vec::new());
    let mut words = rest.into_iter();
    while let Some(word) = words.next() {
        if seen.contains(&word) {
            return fail(format!("{word} given twice"));
        }
        seen.push(word);
        match word {
            "-h" | "--help" => return Some(Err(None)),
            "--live" | "--direct" if mcp => {}
            "--foreground" => foreground = true,
            "--pid" => match words.next().map(str::parse::<i32>) {
                Some(Ok(value @ 1..)) => pid = Some(value as u32),
                _ => return fail("--pid needs a process id from 1 to 2147483647".into()),
            },
            other => return fail(live_refusal(other)),
        }
    }
    match pid {
        Some(pid) => Some(Ok(crate::live::Grant {
            pid: Some(pid),
            foreground,
        })),
        None => fail("--pid PID is required".into()),
    }
}

/// Parse the first non-flag positional argument from argv to determine which
/// subcommand to run.  Cursor-overlay flags are consumed by `CursorConfig`
/// independently; we only care about the first non-`--` arg here.
/// The product's name in messages: Poltergeist for this fork's app, else Cua Driver.
fn product_name() -> &'static str {
    if crate::bundle::is_local_installation() {
        "Poltergeist"
    } else {
        "Cua Driver"
    }
}

fn parse_expected_stop_pid(args: &[String], command: Option<&str>) -> Option<u32> {
    let raw = flag_value(args, "--expected-pid")?;
    if command != Some("stop") {
        eprintln!("--expected-pid is valid only with `cua-driver stop`");
        process::exit(64);
    }
    match raw.parse::<u32>() {
        Ok(pid) if pid != 0 => Some(pid),
        _ => {
            eprintln!("--expected-pid requires a positive integer PID");
            process::exit(64);
        }
    }
}

/// Return the value of `--flag value` from argv, or `None`.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().cloned();
        }
        // Also handle --flag=value form.
        if let Some(rest) = a.strip_prefix(flag) {
            if let Some(val) = rest.strip_prefix('=') {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Return every value of a repeatable `--flag value` or `--flag=value`.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument == flag {
            if let Some(value) = args.get(index + 1) {
                values.push(value.clone());
            }
            index += 2;
            continue;
        }
        if let Some(value) = argument
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            values.push(value.to_owned());
        }
        index += 1;
    }
    values
}

/// Print all tools in the registry, one per line: `name: first sentence`.
pub fn run_list_tools(tools_list: &serde_json::Value) {
    // Sort alphabetically by name to match Swift's
    // `ListToolsCommand.run()` `tools.sorted(by: { $0.name < $1.name })`.
    let mut entries = tools_list
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    entries.sort_by_key(|tool| tool.get("name").and_then(serde_json::Value::as_str));
    for tool in entries {
        let Some(name) = tool.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let description = tool
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let summary = first_sentence(description);
        if summary.is_empty() {
            println!("{name}");
        } else {
            println!("{name}: {summary}");
        }
    }
}

/// Print a tool's full description and JSON input schema.
/// Exits 64 (EX_USAGE) if the tool is unknown.
pub fn run_describe(tools_list: &serde_json::Value, name: &str) {
    let tools = tools_list
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    match tools
        .iter()
        .find(|tool| tool.get("name").and_then(serde_json::Value::as_str) == Some(name))
    {
        None => {
            eprintln!("Unknown tool: {name}");
            eprintln!("Available tools:");
            // Sort alphabetically to match Swift's `printUnknownTool`
            // (`registry.allTools.map(\.name).sorted()`).
            let mut names = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>();
            names.sort();
            for n in names {
                eprintln!("  {n}");
            }
            process::exit(64);
        }
        Some(tool) => {
            let description = tool
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            println!("name: {name}");
            if !description.is_empty() {
                print!("\ndescription:\n{description}");
                if !description.ends_with('\n') {
                    println!();
                }
            }
            print!("\ninput_schema:\n");
            let input_schema = tool
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"type": "object"}));
            let pretty = serde_json::to_string_pretty(&input_schema)
                .unwrap_or_else(|_| input_schema.to_string());
            println!("{pretty}");
        }
    }
}

/// Launch the release or local app through LaunchServices so the daemon uses
/// the matching TCC identity and namespace.
/// the daemon under `LaunchServices` (so it inherits the bundle's
/// TCC attribution), then poll the socket for up to `timeout_secs`
/// seconds. Returns Err with a diagnostic message if `open` failed
/// or the daemon never came up.
///
/// Mirror of Swift `MCPCommand.launchDaemonViaOpen` +
/// `waitForDaemon`. Split into one Rust function because we don't
/// need the post-launch probe separation Swift has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchDaemonErrorKind {
    Failed,
    Timeout,
}

/// Closed, content-free reason a daemon launch failed or timed out. It is
/// the only extra detail MCP start-up telemetry carries; no paths, errors or
/// other text ever cross into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Some reasons are platform-specific.
pub enum LaunchDaemonReason {
    /// `/usr/bin/open` could not be started.
    ExecFailed,
    /// The app bundle is not at the expected path.
    AppBundleMissing,
    /// `open` ran but exited with an error (LaunchServices refused).
    OpenExitedNonzero,
    /// The daemon never created its socket in time.
    SocketNeverAppeared,
    /// The socket exists but nothing answered in time.
    SocketNotAnswering,
    /// The driver's own executable path could not be found.
    ExecutableUnavailable,
    /// Starting the daemon process failed.
    SpawnFailed,
    /// The macOS LaunchAgent is installed but not loaded.
    LaunchAgentNotLoaded,
    /// A launch grant was requested, but the LaunchAgent starts the daemon.
    LaunchAgentIgnoresGrants,
}

/// Why a timed-out launch produced no daemon: no socket at all, or a socket
/// nobody answers on.
fn timeout_reason(socket_path: &str) -> LaunchDaemonReason {
    if std::path::Path::new(socket_path).exists() {
        LaunchDaemonReason::SocketNotAnswering
    } else {
        LaunchDaemonReason::SocketNeverAppeared
    }
}

#[derive(Debug)]
pub struct LaunchDaemonError {
    pub kind: LaunchDaemonErrorKind,
    pub reason: LaunchDaemonReason,
    message: String,
}

impl std::fmt::Display for LaunchDaemonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for LaunchDaemonError {}

pub fn launch_daemon_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    grants: &[String],
) -> Result<(), LaunchDaemonError> {
    let state = DaemonLaunchState {
        grants: grants.to_vec(),
        ..Default::default()
    };
    launch_daemon_with_state_and_wait(
        socket_path,
        timeout_secs,
        &state,
        true,
    )
}

fn wait_for_daemon_listening(socket_path: &str, timeout_secs: u64) -> bool {
    use std::time::{Duration, Instant};

    // 100ms tick matches Swift's `usleep(100_000)`.
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if crate::serve::is_daemon_listening(socket_path) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[cfg(target_os = "macos")]
fn launch_daemon_with_state_and_wait(
    socket_path: &str,
    timeout_secs: u64,
    state: &DaemonLaunchState,
    allow_managed_restart: bool,
) -> Result<(), LaunchDaemonError> {
    use std::process::{Command as Cmd, Stdio};

    // Starting the installed LaunchAgent keeps its `serve` flags; opening the
    // bundle would start a second daemon in the default mode.
    if allow_managed_restart
        && socket_path == crate::serve::default_socket_path()
        && restart_managed_daemon_if_present(&state.grants)?
    {
        if wait_for_daemon_listening(socket_path, timeout_secs) {
            return Ok(());
        }
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Timeout,
            reason: timeout_reason(socket_path),
            message: format!(
                "started the {} LaunchAgent, but the daemon did not appear on {socket_path} \
             within {timeout_secs}s",
                launch_agent_label()
            ),
        });
    }

    // Forward `--socket <path>` to the relaunched daemon when the caller
    // passed a non-default socket via `cua-driver mcp --socket /path`.
    // Without this the daemon would listen on `default_socket_path()`,
    // and the proxy would block forever waiting for a daemon on the
    // user-supplied path that never comes up. Only added when the path
    // actually differs from the default, so the common case keeps the
    // shorter `open` argv (and matches Swift's invocation byte-for-byte).
    let app_name = crate::bundle::app_name();
    let cli_name = crate::bundle::cli_name();
    let app_path = crate::bundle::app_bundle_path();
    let pass_socket = socket_path != crate::serve::default_socket_path();
    // Launch the resolved bundle by path rather than `-a <name>`: when more
    // than one copy is registered (for example `/Applications` and
    // `~/Applications`), LaunchServices may otherwise pick a different copy
    // than the one this CLI belongs to, with different TCC grants.
    let open_args = daemon_launch_arguments(&app_path, socket_path, state);
    // `daemon_launch_arguments` keeps forwarding the legacy compatibility flag
    // so existing launch configurations behave the same across proxy and
    // in-process paths. It currently has no tool-surface effect.
    let status = Cmd::new("/usr/bin/open")
        // `-n` forces a new instance: CuaDriver.app might already be
        // running from a previous MCP session, and without `-n`, `open
        // -a` would re-use it and drop our `--args serve`, leaving no
        // daemon up. `-g` keeps the new instance backgrounded —
        // LSUIElement=true in Info.plist already does this but the
        // flag makes it explicit and matches Swift's invocation.
        .args(&open_args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let status = status.map_err(|error| LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Failed,
        reason: LaunchDaemonReason::ExecFailed,
        message: format!("failed to exec `/usr/bin/open`: {error}"),
    })?;

    if !status.success() {
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: if std::path::Path::new(&app_path).exists() {
                LaunchDaemonReason::OpenExitedNonzero
            } else {
                LaunchDaemonReason::AppBundleMissing
            },
            message: format!(
                "launching `{app_path}` exited {:?}{}. Check that {app_name} is installed \
             at that path, then run `{cli_name} permissions grant`.",
                status.code(),
                if pass_socket {
                    format!(" (socket {socket_path})")
                } else {
                    String::new()
                },
            ),
        });
    }

    // Poll the UDS until the daemon answers a probe or we time out.
    if wait_for_daemon_listening(socket_path, timeout_secs) {
        return Ok(());
    }

    Err(LaunchDaemonError {
        kind: LaunchDaemonErrorKind::Timeout,
        reason: timeout_reason(socket_path),
        message: format!(
            "daemon did not appear on {socket_path} within {timeout_secs}s. If this \
         is the first launch, grant Accessibility + Screen Recording to \
         {app_name}.app in System Settings and retry."
        ),
    })
}

/// Labels from the operate guide and `install-local.sh --autostart`.
#[cfg(target_os = "macos")]
fn launch_agent_label() -> &'static str {
    if crate::bundle::is_local_installation() {
        "com.awesamarth.poltergeist"
    } else {
        "com.trycua.cua-driver"
    }
}

/// `Ok(false)` only when no agent is installed. An agent that is installed but
/// not loaded is refused rather than loaded, so `launchctl unload` keeps the
/// daemon off.
#[cfg(target_os = "macos")]
fn restart_managed_daemon_if_present(grants: &[String]) -> Result<bool, LaunchDaemonError> {
    use std::process::{Command as Cmd, Stdio};
    let launchctl = |args: &[&str]| {
        Cmd::new("/bin/launchctl")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let label = launch_agent_label();
    let uid = rustix::process::getuid().as_raw();
    let service = format!("gui/{uid}/{label}");
    if launchctl(&["print", &service]) {
        // The agent's daemon takes its own `serve` arguments, so a grant
        // passed here would be silently dropped.
        if !grants.is_empty() {
            return Err(LaunchDaemonError {
                kind: LaunchDaemonErrorKind::Failed,
                reason: LaunchDaemonReason::LaunchAgentIgnoresGrants,
                message: format!(
                    "the {label} LaunchAgent starts the daemon with its own `serve` arguments, \
                     so `--grant {}` cannot apply; add it to the agent's ProgramArguments instead",
                    grants.join(" --grant ")
                ),
            });
        }
        // Without `-k`, a daemon that is still starting is left alone.
        if launchctl(&["kickstart", &service]) {
            return Ok(true);
        }
        // Opening the app instead would start a second daemon beside the agent.
        return Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: LaunchDaemonReason::SpawnFailed,
            message: format!(
                "`launchctl kickstart {service}` failed; run `launchctl print {service}` \
                 to see why the {label} LaunchAgent cannot start"
            ),
        });
    }
    let plist = std::env::var_os("HOME").map(|home| {
        std::path::PathBuf::from(home)
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    });
    match plist {
        Some(plist) if plist.is_file() => Err(LaunchDaemonError {
            kind: LaunchDaemonErrorKind::Failed,
            reason: LaunchDaemonReason::LaunchAgentNotLoaded,
            message: format!(
                "the {label} LaunchAgent is installed but not loaded; run \
                 `launchctl load \"$HOME/Library/LaunchAgents/{label}.plist\"` to start the daemon"
            ),
        }),
        _ => Ok(false),
    }
}

#[cfg(target_os = "macos")]
fn daemon_launch_arguments(
    app: &str,
    socket_path: &str,
    state: &DaemonLaunchState,
) -> Vec<String> {
    let mut args = vec![
        "-n".to_owned(),
        "-g".to_owned(),
        app.to_owned(),
        "--args".to_owned(),
        "serve".to_owned(),
    ];
    if socket_path != crate::serve::default_socket_path() {
        args.extend(["--socket".to_owned(), socket_path.to_owned()]);
    }
    append_daemon_launch_state(&mut args, state);
    args
}

fn append_daemon_launch_state(
    args: &mut Vec<String>,
    state: &DaemonLaunchState,
) {
    if let Some(mode) = &state.permission_mode {
        args.extend(["--permission-mode".to_owned(), mode.clone()]);
    }
    if state.dangerously_bypass_approvals {
        args.push("--dangerously-bypass-approvals".to_owned());
    }
    if let Some(manifest) = &state.capability_manifest {
        args.extend(["--capability-manifest".to_owned(), manifest.clone()]);
    }
    if state.approve_capability_manifest {
        args.push("--approve-capability-manifest".to_owned());
    }
    if state.no_permissions_gate {
        args.push("--no-permissions-gate".to_owned());
    }
    if state.no_automation_prompts {
        args.push("--no-automation-prompts".to_owned());
    }
    for grant in &state.grants {
        args.extend(["--grant".to_owned(), grant.clone()]);
    }
}

pub fn run_mcp_via_daemon_proxy(
    socket: Option<String>,
    grants: &[String],
    text_only: bool,
) -> anyhow::Result<()> {
    // The UIAccess helper is a daemon-internal privilege boundary. Public MCP
    // clients always enter through the canonical service authorization path;
    // they must never select the helper merely because its pipe exists.
    let socket_path = socket.unwrap_or_else(crate::serve::default_socket_path);

    ensure_mcp_daemon(&socket_path, grants)?;
    run_mcp_runtime(crate::proxy::run_proxy(socket_path, text_only, grants))
}

/// Negotiate the live surface with the daemon so TCC attribution and
/// ScreenCaptureKit stay inside the signed macOS app. Only a confirmed
/// unversioned peer uses the old packed stream or registry proxy.
pub fn run_packed_mcp_via_daemon_proxy(
    socket: Option<String>,
    grants: &[String],
    grant: crate::live::Grant,
) -> anyhow::Result<()> {
    let socket_path = socket.unwrap_or_else(crate::serve::default_socket_path);
    ensure_mcp_daemon(&socket_path, grants)?;
    run_mcp_runtime(async move {
        match crate::live::proxy(&socket_path, grant).await? {
            crate::live::ProxyOutcome::Completed => Ok(()),
            crate::live::ProxyOutcome::Unsupported => {
                eprintln!(
                    "{}: running daemon does not support packed_mcp_stream yet; falling back to legacy MCP proxy. Restart the daemon to enable packed mode.",
                    crate::bundle::cli_name()
                );
                crate::proxy::run_proxy(socket_path, false, grants).await
            }
        }
    })
}

/// Use the same endpoint, grant and embedded-host rules on startup and recovery.
pub(crate) fn ensure_mcp_daemon(
    socket_path: &str,
    grants: &[String],
) -> anyhow::Result<()> {
    let already_running = crate::serve::is_daemon_listening(socket_path);
    if already_running && !grants.is_empty() {
        anyhow::bail!(
            "--grant configures a newly launched runtime and cannot modify the daemon already listening on {socket_path}; restart it with the same --grant option"
        );
    }
    if !already_running {
        // Never replace an embedded host's TCC identity by launching the
        // standalone CuaDriver.app daemon.
        if cua_driver_core::embedded_mode() {
            anyhow::bail!(
                "no Cua Driver daemon listening on {socket_path}. Start one with \
                 `cua-driver serve --socket {socket_path}` and retry. Embedded hosts \
                 must spawn `cua-driver serve --embedded` before starting the MCP proxy."
            );
        }
        {
            let app_name = crate::bundle::app_name();
            eprintln!(
                "{}: mcp launched without {app_name}.app's TCC grants; \
                 auto-launching the installed {app_name}.app daemon \
                 and proxying MCP requests through it.",
                crate::bundle::cli_name()
            );
        }
        launch_daemon_and_wait(socket_path, 10, grants)?;
    }
    Ok(())
}

pub(crate) fn run_mcp_runtime<T>(future: impl std::future::Future<Output = T>) -> T {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let result = rt.block_on(future);
    // Tokio stdin can leave an uncancellable blocking read on shutdown.
    rt.shutdown_background();
    result
}

/// Invoke a tool through the required running daemon. Prints result to stdout
/// on success and stderr on failure. Exits non-zero when the daemon is absent,
/// unreachable, or the tool returns an error.
/// When `screenshot_out_file` is provided, image content is written there
/// instead of emitted as base64 on stdout.
///
/// `socket` — override the daemon socket path (from --socket flag).
fn ensure_compatible_daemon(socket_path: &str) -> Result<(), String> {
    let driver = cua_driver_sdk::CuaDriver::connect(Some(socket_path.to_owned()))
        .map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("create compatibility runtime: {error}"))?;
    runtime
        .block_on(driver.metadata())
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn require_compatible_daemon(socket_path: &str) {
    if let Err(error) = ensure_compatible_daemon(socket_path) {
        eprintln!("Cua Driver daemon on {socket_path} is incompatible: {error}");
        process::exit(1);
    }
}

#[cfg(all(test, unix))]
mod daemon_compatibility_tests {
    use super::ensure_compatible_daemon;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    #[test]
    fn incompatible_daemon_is_refused_before_a_cli_action_can_dispatch() {
        let directory = cua_driver_testkit::socket_tempdir().unwrap();
        let socket = directory.path().join("driver.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request_line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut request_line)
                .unwrap();
            let request: serde_json::Value = serde_json::from_str(&request_line).unwrap();
            assert_eq!(request["method"], "metadata");

            let mut metadata = cua_driver_core::daemon::current_daemon_metadata();
            metadata.contract_version = "incompatible-test-contract".into();
            let mut writer = stream;
            writeln!(
                writer,
                "{}",
                serde_json::json!({"ok": true, "result": metadata})
            )
            .unwrap();
        });

        let error = ensure_compatible_daemon(socket.to_str().unwrap()).unwrap_err();
        assert!(error.contains("incompatible daemon"), "{error}");
        server.join().unwrap();
    }
}

/// `page` reads (`get_text`, `query_dom`) return the page text as a text
/// block next to structured metadata, so `call` prints both by default.
fn call_keeps_text(tool: &str, args: Option<&serde_json::Value>) -> bool {
    tool == "page"
        && matches!(
            args.and_then(|a| a["action"].as_str()),
            Some("get_text" | "query_dom")
        )
}

#[cfg(test)]
mod call_tests {
    use super::{call_keeps_text, render_call_stdout};

    #[test]
    fn call_page_read_preserves_text_with_structured_content() {
        let result = serde_json::json!({
            "content": [{"type": "text", "text": "Page body"}],
            "structuredContent": {"source": "ax"}
        });
        for action in ["get_text", "query_dom"] {
            let args = serde_json::json!({"action": action});
            let with_text = call_keeps_text("page", Some(&args));
            let out = render_call_stdout(&result, None, false, with_text).unwrap();
            assert!(out.ends_with("\nPage body"), "{out}");
        }
        assert!(!call_keeps_text("other", None));
        assert!(!call_keeps_text(
            "page",
            Some(&serde_json::json!({"action": "click"}))
        ));
        let out = render_call_stdout(&result, None, false, false).unwrap();
        assert!(!out.contains("Page body"), "{out}");
    }
}

/// The command that starts a daemon on `socket_path` when a daemon-only
/// command finds none (#4802).
///
/// `call` never starts one itself. On macOS the daemon must run as the Cua
/// Driver app through LaunchServices, so it uses the app's own Accessibility
/// and Screen Recording grants. A bare `serve` from a shell would run inside
/// the caller's process tree and use the caller's grants instead. An embedded
/// host runs its own daemon in its process tree, so it keeps `serve`.
fn daemon_start_hint(socket_path: &str) -> String {
    let cli_name = crate::bundle::cli_name();
    let default_socket = socket_path == crate::serve::default_socket_path();
    let socket = shell_argument(socket_path);
    #[cfg(target_os = "macos")]
    if !cua_driver_core::embedded_mode() {
        return if default_socket {
            format!("Start it with: {cli_name} permissions grant")
        } else {
            // LaunchServices starts the app in `/`, so a relative path would
            // name a different socket than the one this command used.
            let absolute = std::path::absolute(socket_path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| socket_path.to_owned());
            let app = shell_argument(&crate::bundle::app_bundle_path());
            // `sockaddr_un.sun_path` holds 104 bytes on macOS, NUL included.
            const MAX_SOCKET_PATH: usize = 103;
            if absolute.len() > MAX_SOCKET_PATH {
                format!(
                    "{} is longer than the {MAX_SOCKET_PATH} bytes macOS allows for a socket path. \
                     Start it with: open -n -g {app} --args serve --socket <shorter absolute path>, \
                     then pass the same --socket here.",
                    shell_argument(&absolute)
                )
            } else {
                format!(
                    "Start it with: open -n -g {app} --args serve --socket {}",
                    shell_argument(&absolute)
                )
            }
        };
    }
    if default_socket {
        format!("Start it with: {cli_name} serve")
    } else {
        format!("Start it with: {cli_name} serve --socket {socket}")
    }
}

/// Quote `value` so a hint stays one argument when pasted into a POSIX
/// shell. Windows pipe names are printed as they are.
fn shell_argument(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:,@%=".contains(c));
    if plain || cfg!(target_os = "windows") {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

/// Compatibility with a daemon from before session negotiation.
fn legacy_call(
    socket_path: &str,
    tool: &str,
    args_for_daemon: serde_json::Value,
) -> anyhow::Result<crate::serve::DaemonResponse> {
    let named_session = args_for_daemon
        .get("session")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|session| !session.is_empty() && session != "default");
    // One-shot CLI processes share one daemon-scoped ownership namespace
    // for explicit public labels. The daemon adds its runtime prefix, so
    // this cannot attach to another daemon generation or transport kind.
    // Anonymous calls keep their disposable per-process lease below.
    let transport_session = if named_session {
        "cli-explicit".to_owned()
    } else {
        format!("cli-{}", uuid::Uuid::new_v4())
    };
    let req = crate::serve::DaemonRequest {
        method: "call".into(),
        name: Some(tool.to_owned()),
        args: Some(args_for_daemon),
        // Every one-shot call owns one disposable implicit transport
        // session. The daemon closes all lifecycle state attached to it
        // synchronously after the response is received.
        session_id: Some(transport_session.clone()),
        observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
    };
    let response = crate::serve::send_request(socket_path, &req);
    if !named_session {
        let cleanup = crate::serve::DaemonRequest {
            method: "session_end".into(),
            name: None,
            args: None,
            session_id: Some(transport_session),
            observation_origin: None,
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let cleanup_result = crate::serve::send_request(socket_path, &cleanup);
        if let Err(error) = cleanup_result {
            eprintln!("warning: disposable session cleanup failed: {error}");
        }
    }
    response
}

pub fn run_call(
    tool: &str,
    json_args: Option<serde_json::Value>,
    screenshot_out_file: Option<String>,
    text_only: bool,
    socket_override: Option<String>,
) {
    // One-shot public calls remain service-backed so policy, session state,
    // AppStateEngine caches, and platform identity have one enforcement point.
    // The Windows UIAccess helper is daemon-internal: routing an untrusted CLI
    // directly to it would bypass this authorization path.
    //
    // When `socket_override` is Some (i.e. caller passed `--socket <path>`),
    // route directly to that path and skip the platform default. Used by
    // integration tests to drive a tempfile-socketed daemon.
    let socket_path = socket_override.unwrap_or_else(crate::serve::default_socket_path);
    if !crate::serve::is_daemon_listening(&socket_path) {
        eprintln!(
            "Cua Driver daemon is not running on {socket_path}. \
             `call` does not start it automatically.\n{}",
            daemon_start_hint(&socket_path)
        );
        process::exit(1);
    }
    require_compatible_daemon(&socket_path);

    {
        let mut args_for_daemon = json_args
            .clone()
            .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
        cua_driver_core::tool_args::sanitize_reserved_args(&mut args_for_daemon);
        let response = match crate::proxy::stream::cli_call(&socket_path, tool, &args_for_daemon) {
            Ok(None) => legacy_call(&socket_path, tool, args_for_daemon),
            Ok(Some(response)) => Ok(response),
            Err(error) => Err(error),
        };
        match response {
            Ok(resp) => {
                if resp.ok {
                    if let Some(result) = resp.result {
                        let is_error = result
                            .get("isError")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        // Walk the content array once: pick up any Image
                        // payloads (either to write to --screenshot-out-file
                        // or to merge into structuredContent below).
                        let mut image_b64: Option<(String, String)> = None;
                        if let Some(content) = result.get("content").and_then(|v| v.as_array()) {
                            for item in content {
                                if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                                    let b64 = item
                                        .get("data")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_owned);
                                    let mime = item
                                        .get("mimeType")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("image/png")
                                        .to_owned();
                                    if let Some(b64) = b64 {
                                        if let Some(ref path) = screenshot_out_file {
                                            use base64::Engine as _;
                                            match base64::engine::general_purpose::STANDARD
                                                .decode(&b64)
                                            {
                                                Ok(bytes) => {
                                                    if let Err(e) = std::fs::write(path, &bytes) {
                                                        eprintln!("--screenshot-out-file: failed to write {path}: {e}");
                                                    }
                                                }
                                                Err(e) => {
                                                    eprintln!("--screenshot-out-file: base64 decode failed: {e}");
                                                }
                                            }
                                        } else {
                                            // Stash for the structuredContent merge below.
                                            image_b64 = Some((b64, mime));
                                        }
                                    }
                                }
                            }
                        }
                        let with_text = call_keeps_text(tool, json_args.as_ref());
                        if let Some(out) =
                            render_call_stdout(&result, image_b64, text_only, with_text)
                        {
                            println!("{out}");
                        }
                        if is_error {
                            process::exit(1);
                        }
                    }
                } else {
                    if let Some(err) = resp.error {
                        eprintln!("{err}");
                    }
                    let exit_code = resp.exit_code.unwrap_or(1);
                    process::exit(exit_code);
                }
            }
            Err(e) => {
                eprintln!("Cua Driver daemon request on {socket_path} failed: {e}");
                process::exit(1);
            }
        }
    }
}

/// What `cua-driver call` prints to stdout for one tool result.
///
/// By default a tool's `structuredContent` is printed as JSON (with any image
/// payload merged in) and its text blocks are left out, because for most tools
/// the text only restates the structured data. Tools whose output is prose,
/// such as `get_guide` (which also carries the guide as structured `text`),
/// read better as plain text. `text_only` (`--text`) prints the text blocks instead; a result
/// with no text blocks falls back to the default output. `with_text` prints
/// the text blocks after the JSON, for the `page` reads in `call_keeps_text`.
fn render_call_stdout(
    result: &serde_json::Value,
    image: Option<(String, String)>,
    text_only: bool,
    with_text: bool,
) -> Option<String> {
    let text_blocks: Vec<&str> = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(|content| {
            content
                .iter()
                .filter(|item| item.get("type").and_then(serde_json::Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(serde_json::Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    if text_only && !text_blocks.is_empty() {
        return Some(text_blocks.join("\n"));
    }
    if let Some(structured) = result.get("structuredContent") {
        // Merge image data into the structured payload so a daemon-routed
        // image response still emits `screenshot_png_b64`.
        // Previously this path dropped the image entirely when no
        // --screenshot-out-file was given.
        let mut obj = structured.clone();
        if let Some((b64, mime)) = image {
            if let serde_json::Value::Object(ref mut map) = obj {
                map.insert("screenshot_png_b64".into(), serde_json::Value::String(b64));
                map.insert(
                    "screenshot_mime_type".into(),
                    serde_json::Value::String(mime),
                );
            }
        }
        let mut out = serde_json::to_string_pretty(&obj).unwrap_or_else(|_| obj.to_string());
        if with_text && !text_blocks.is_empty() {
            out.push('\n');
            out.push_str(&text_blocks.join("\n"));
        }
        return Some(out);
    }
    if text_blocks.is_empty() {
        None
    } else {
        Some(text_blocks.join("\n"))
    }
}

/// `cua-driver permissions status|grant`.
pub fn run_permissions_cmd(subcommand: &str, json: bool) {
    match subcommand {
        "status" => run_permissions_status(json),
        "grant" => run_permissions_grant(),
        other => {
            eprintln!("unknown permissions subcommand '{other}'. Valid: status, grant.");
            process::exit(64);
        }
    }
}

/// Report the Accessibility and Screen Recording status Cua Driver runs
/// with — reliably, or not at all.
///
/// macOS attributes these permissions to the *responsible process*. When
/// the background service is running, we ask it: its answer is the one its
/// tool calls get, and its `source` names whose grants they are (Cua
/// Driver's own, or the app that started it). When it isn't, we start the
/// app briefly in the background (LaunchServices, so it is its own
/// responsible process) to read the status, then it exits. We never fall
/// back to an in-process check: that would report the *calling terminal's*
/// grants and could print "on" while Cua Driver itself has none. If no
/// reliable answer is possible we say so and give exactly one next step.
/// Never raises a prompt.
fn run_permissions_status(json: bool) {
    let socket = crate::serve::default_socket_path();
    let cli_name = crate::bundle::cli_name();

    let is_listening = crate::serve::is_daemon_listening(&socket);
    let daemon_status: Option<serde_json::Value> = if is_listening {
        let req = crate::serve::DaemonRequest {
            method: "call".into(),
            name: Some("check_permissions".into()),
            args: Some(serde_json::json!({ "prompt": false })),
            session_id: None,
            observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
            client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
        };
        let result = crate::serve::send_request(&socket, &req)
            .ok()
            .filter(|r| r.ok)
            .and_then(|r| r.result);
        if let Some(content) = result
            .as_ref()
            .filter(|res| !json && res["structuredContent"].get("accessibility").is_none())
            .and_then(|res| res["content"].as_array())
        {
            for text in content.iter().filter_map(|item| item["text"].as_str()) {
                println!("{text}");
            }
            return;
        }
        result
            .as_ref()
            .and_then(|result| daemon_permission_status(result, json))
    } else {
        None
    };
    // Not running (or not able to answer yet): read it from the app itself.
    #[cfg(target_os = "macos")]
    let daemon_status = daemon_status.or_else(read_permissions_via_launchservices);

    let Some(mut structured) = daemon_status else {
        // No reliable answer. Emit NO accessibility/screen_recording booleans —
        // nothing downstream can misread a false "on".
        let (reason, next_step) = permission_status_unavailable(cli_name, is_listening);
        if json {
            let payload = serde_json::json!({
                "daemon_running": is_listening,
                "status": "unknown",
                "reason": reason,
                "next_step": next_step,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
            );
            return;
        }
        println!("{reason}");
        println!("Next: {next_step}");
        return;
    };

    if json {
        if let Some(object) = structured.as_object_mut() {
            object
                .entry("daemon_running")
                .or_insert(serde_json::Value::Bool(is_listening));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string())
        );
        return;
    }
    print!("{}", permission_status_text(&structured, cli_name));
}

fn daemon_permission_status(result: &serde_json::Value, json: bool) -> Option<serde_json::Value> {
    let status = result.get("structuredContent")?;
    // Only macOS uses the grant formatter. Windows and Linux supply their
    // own human-readable text and report capabilities in structuredContent.
    let native = (status["uia"].is_boolean() && status["post_message"].is_boolean())
        || (status["x11"].is_boolean() && status["wayland"].is_boolean());
    (status.get("accessibility").is_some() || (json && native)).then(|| status.clone())
}

/// Trust the booleans only when they belong to the Cua Driver app itself
/// (`driver-daemon`): otherwise they are the launching app's grants. A
/// missing `source` (non-macOS, no per-app permissions) is trusted as-is.
#[cfg(any(target_os = "macos", test))]
fn answers_for_cua_driver(structured: &serde_json::Value) -> bool {
    structured
        .get("source")
        .and_then(|src| src.get("attribution"))
        .and_then(|v| v.as_str())
        .map(|a| a == "driver-daemon")
        .unwrap_or(true)
}

/// Read the status by starting the installed app briefly in the background.
#[cfg(target_os = "macos")]
fn read_permissions_via_launchservices() -> Option<serde_json::Value> {
    if !std::path::Path::new(&crate::bundle::app_bundle_path()).exists() {
        return None;
    }
    launchservices_permission_host(false, false)
        .ok()
        .filter(answers_for_cua_driver)
}

/// Why no reliable status is available, and the one thing to do next.
fn permission_status_unavailable(cli_name: &str, is_listening: bool) -> (String, String) {
    #[cfg(target_os = "macos")]
    {
        let _ = is_listening;
        let app_path = crate::bundle::app_bundle_path();
        if !std::path::Path::new(&app_path).exists() {
            return (
                format!("Cua Driver isn't installed in Applications ({app_path} is missing)."),
                "install it with `jevdrive setup`.".to_owned(),
            );
        }
        (
            format!("Couldn't read {}'s permissions: the app didn't answer.", product_name()),
            format!("run `{cli_name} permissions grant`, which opens a guide and checks again."),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        if is_listening {
            return (
                "Cua Driver is running but didn't report its permissions.".to_owned(),
                format!("restart it with `{cli_name} stop`, then `jevdrive setup`."),
            );
        }
        (
            format!("Couldn't read {0}'s permissions: {0} isn't running.", product_name()),
            format!("start it with `{cli_name} serve`, then run this again."),
        )
    }
}

/// The plain-words status a person reads.
fn permission_status_text(structured: &serde_json::Value, cli_name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let b = |k: &str| structured.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let on_off = |on: bool| if on { "✅ on" } else { "❌ off" };
    let ax = b("accessibility");
    let sr = b("screen_recording");
    let _ = writeln!(
        out,
        "Accessibility (use your mouse and keyboard): {}",
        on_off(ax)
    );
    let _ = writeln!(
        out,
        "Screen Recording (see your screen):          {}",
        on_off(sr)
    );
    match structured
        .get("screen_recording_capturable")
        .and_then(|v| v.as_bool())
    {
        Some(true) => {
            let _ = writeln!(out, "Test screenshot:                             ✅ works");
        }
        Some(false) => {
            let _ = writeln!(
                out,
                "Test screenshot:                             ❌ failed"
            );
            if sr {
                let _ = writeln!(
                    out,
                    "  Screen Recording is on, but a test screenshot still failed."
                );
            }
        }
        None => {
            if let Some(day) = direct_capture_verified_on(structured) {
                let _ = writeln!(
                    out,
                    "Test screenshot:                             ✅ worked on {day} \
                     (checked by `{cli_name} permissions grant`)"
                );
            } else if sr {
                let _ = writeln!(
                    out,
                    "Test screenshot:                             not checked yet"
                );
            }
        }
    }
    let source = structured.get("source");
    let attribution = source
        .and_then(|s| s.get("attribution"))
        .and_then(|v| v.as_str());
    if attribution == Some("host") {
        let _ = writeln!(
            out,
            "These are the permissions of the app Cua Driver runs inside."
        );
        if !(ax && sr) {
            let _ = writeln!(
                out,
                "Next: turn them on for the app Cua Driver runs inside."
            );
        }
        return out;
    }
    if attribution == Some("caller") {
        let starter = source
            .and_then(|s| {
                s.get("responsible_bundle_id")
                    .and_then(|v| v.as_str())
                    .or_else(|| s.get("responsible_executable").and_then(|v| v.as_str()))
            })
            .unwrap_or("the app that started Cua Driver");
        let _ = writeln!(
            out,
            "These are the permissions of {starter}, not the Cua Driver app. \
             Cua Driver uses them for as long as it runs this way."
        );
        if !(ax && sr) {
            let _ = writeln!(
                out,
                "Next: turn them on for {starter}, or run `{cli_name} stop` and then \
                 `{cli_name} permissions grant` to use Cua Driver's own permissions."
            );
        }
        return out;
    }
    let direct_capture_unverified = structured.get("direct_capture_status")
        == Some(&serde_json::json!("not_checked"))
        && direct_capture_verified_on(structured).is_none();
    if !(ax && sr) || direct_capture_unverified {
        let _ = writeln!(out, "Next: run `{cli_name} permissions grant`.");
    }
    out
}

/// The UTC day of the last successful `permissions grant` test screenshot.
/// The platform clears this record whenever a later probe fails.
fn direct_capture_verified_on(structured: &serde_json::Value) -> Option<&str> {
    structured
        .get("direct_capture_verification")?
        .get("verified_at")?
        .as_str()?
        .get(..10)
}

/// Whether an earlier `permissions grant` had already recorded a working
/// test screenshot, read from the status taken before this run's probe. A
/// record means macOS may have answered from its saved consent without asking.
#[cfg(any(target_os = "macos", test))]
fn permission_grant_direct_capture_history(before: &serde_json::Value) -> String {
    match direct_capture_verified_on(before) {
        Some(day) => format!(
            "A test screenshot had already worked on {day}, so macOS may not have asked again."
        ),
        None => {
            format!("This is the first working test screenshot recorded for this {}.", product_name())
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn permission_flag(structured: &serde_json::Value, key: &str) -> bool {
    structured
        .get(key)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_is_ready(structured: &serde_json::Value) -> bool {
    permission_flag(structured, "accessibility")
        && permission_flag(structured, "screen_recording")
        && permission_flag(structured, "screen_recording_capturable")
        && structured
            .get("direct_capture_verification_error")
            .is_none()
        && structured
            .get("direct_capture_verification")
            .is_some_and(serde_json::Value::is_object)
}

#[cfg(any(target_os = "macos", test))]
fn permission_grant_needs_direct_capture(structured: &serde_json::Value) -> bool {
    permission_flag(structured, "screen_recording")
        && !permission_flag(structured, "screen_recording_capturable")
}

#[cfg(any(target_os = "macos", test))]
fn permission_status_request() -> crate::serve::DaemonRequest {
    crate::serve::DaemonRequest {
        method: "call".into(),
        name: Some("check_permissions".into()),
        args: Some(serde_json::json!({
            "prompt": false,
            "probe_direct_capture": false,
        })),
        session_id: None,
        observation_origin: Some(crate::serve::ToolObservationOrigin::Direct),
        client_kind: Some(cua_driver_core::daemon::DaemonClientKind::Cli),
    }
}

/// Handle the private LaunchServices child used by `permissions grant`.
///
/// This runs before ordinary CLI wrapping and never opens a daemon socket. The
/// app bundle asks macOS for the grants under its own responsible-process
/// identity, and macOS remains the only surface that can approve them.
#[cfg(target_os = "macos")]
pub fn run_permissions_host_request_if_requested() -> Option<i32> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().map(String::as_str) != Some(platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG)
    {
        return None;
    }
    if !crate::bundle::is_executable_inside_cuadriver_app() {
        eprintln!("permission host request requires the installed CuaDriver app bundle");
        return Some(77);
    }
    let result_file = args
        .windows(2)
        .find(|pair| pair[0] == "--result-file")
        .map(|pair| pair[1].clone());
    let Some(result_file) = result_file else {
        eprintln!("permission host request omitted --result-file");
        return Some(64);
    };
    let result_path = std::path::Path::new(&result_file);
    let expected_parent = std::fs::canonicalize(std::env::temp_dir()).ok();
    let actual_parent = result_path.parent().and_then(|parent| {
        std::fs::canonicalize(parent)
            .ok()
            .or_else(|| Some(parent.to_path_buf()))
    });
    let valid_name = result_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("cua-driver-permissions-") && name.ends_with(".json"));
    if !valid_name || expected_parent != actual_parent {
        eprintln!("permission host result path is outside the private temporary-file namespace");
        return Some(64);
    }
    let probe_direct_capture = args.iter().any(|arg| arg == "--probe-direct-capture");
    let prompt = !args.iter().any(|arg| arg == "--status-only");
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("permission host runtime failed: {error}");
            return Some(70);
        }
    };
    let result = runtime.block_on(
        platform_macos::tools::request_permissions_from_launchservices_host(
            prompt,
            probe_direct_capture,
        ),
    );
    let payload = match serde_json::to_vec(&result) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("permission host result serialization failed: {error}");
            return Some(70);
        }
    };
    let write_result = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(result_path)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(&payload)
        });
    match write_result {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("permission host result write failed: {error}");
            Some(74)
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn request_permissions_via_launchservices(
    probe_direct_capture: bool,
) -> Result<serde_json::Value, String> {
    launchservices_permission_host(true, probe_direct_capture)
}

/// Start the installed app through LaunchServices (so it is its own
/// responsible process), let it read — and with `prompt`, request the next
/// missing permission — and return its structured status.
#[cfg(target_os = "macos")]
fn launchservices_permission_host(
    prompt: bool,
    probe_direct_capture: bool,
) -> Result<serde_json::Value, String> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    use std::process::{Command as ProcessCommand, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("system clock unavailable: {error}"))?
        .as_nanos();
    let result_file = std::env::temp_dir().join(format!(
        "cua-driver-permissions-{}-{nonce}.json",
        std::process::id()
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&result_file)
        .map_err(|error| format!("create permission result file: {error}"))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("secure permission result file: {error}"))?;

    let app_name = crate::bundle::app_name();
    let app_path = crate::bundle::app_bundle_path();
    let mut args = vec![
        "-n".to_owned(),
        "-W".to_owned(),
        "-g".to_owned(),
        app_path.to_owned(),
        "--args".to_owned(),
        platform_macos::tools::PERMISSIONS_HOST_REQUEST_ARG.to_owned(),
        "--result-file".to_owned(),
        result_file.to_string_lossy().into_owned(),
    ];
    if probe_direct_capture {
        args.push("--probe-direct-capture".to_owned());
    }
    if !prompt {
        args.push("--status-only".to_owned());
    }
    let mut child = ProcessCommand::new("/usr/bin/open")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("launch {app_name} permission host: {error}"))?;
    let status = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "{app_name} permission host timed out after 180 seconds"
                    ));
                }
                Err(error) => break Err(format!("wait for {app_name} permission host: {error}")),
            }
        }
    };
    let payload = status.and_then(|status| {
        if !status.success() {
            return Err(format!(
                "{app_name} permission host exited with {:?}",
                status.code()
            ));
        }
        std::fs::read(&result_file).map_err(|error| format!("read permission host result: {error}"))
    });
    let _ = std::fs::remove_file(&result_file);
    let payload = payload?;
    let result: serde_json::Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("parse permission host result: {error}"))?;
    result
        .get("structuredContent")
        .cloned()
        .ok_or_else(|| "permission host returned no structured status".to_owned())
}

/// Launch CuaDriver via LaunchServices so the permission prompt attributes to
/// com.trycua.driver, wait (user-paced) for the daemon to come up — its socket
/// only appears once the permissions gate passes, i.e. the grant was given —
/// then report the driver's own status.
fn run_permissions_grant() {
    #[cfg(target_os = "macos")]
    {
        let cli_name = crate::bundle::cli_name();
        let app_name = crate::bundle::app_name();
        let app_path = crate::bundle::app_bundle_path();
        let bundle_id = crate::bundle::bundle_id();
        let socket = crate::serve::default_socket_path();
        let daemon_already_running = crate::serve::is_daemon_listening(&socket);
        if daemon_already_running {
            println!("Cua Driver is running. Checking its permissions…");
            println!(
                "If a switch is off, macOS shows a prompt and Cua Driver appears in \
                 System Settings. Turn its switch on there."
            );
        } else {
            println!("Opening {} to set up its permissions.", product_name());
            println!(
                "A small window walks you through two switches in System Settings: \
                 Accessibility, then Screen Recording. This command continues by itself."
            );
            if let Err(e) = launch_daemon_and_wait(
                &socket,
                180,
                &[],
            ) {
                eprintln!("\nCua Driver didn't start: {e}");
                eprintln!(
                    "Turn on Cua Driver under Accessibility and Screen Recording in \
                     System Settings → Privacy & Security, then run `{cli_name} permissions grant` again."
                );
                process::exit(1);
            }
        }
        // Since #1761 the daemon binds its socket IMMEDIATELY — before the
        // permissions gate completes — so the first `check_permissions`
        // query returns "pending" while the grant is still missing. First poll
        // only the non-prompting TCC preflight booleans. Direct
        // ScreenCaptureKit access has its own Tahoe consent and is requested
        // explicitly below, after we explain the system dialog.
        //
        // The gate uses short-lived probes because `AXIsProcessTrusted` is
        // cached per process. While those probes are pending, the stable daemon
        // rejects tool calls with a retryable response; tolerate that state
        // rather than bailing on the first non-success response.
        let req = permission_status_request();
        // A dedicated LaunchServices child requests the grants under the
        // CuaDriver app identity. No prompt-capable method exists on the
        // agent-reachable daemon socket.
        let staged_status = request_permissions_via_launchservices(false).ok();
        let poll_deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
        let mut ax = staged_status
            .as_ref()
            .is_some_and(|status| permission_flag(status, "accessibility"));
        let mut sr = staged_status
            .as_ref()
            .is_some_and(|status| permission_flag(status, "screen_recording"));
        // The request above asks for one permission (Accessibility first).
        // Screen Recording is asked for once Accessibility is on, so macOS
        // never has two Cua Driver prompts up at once. A Cua Driver we just
        // started runs its own guide, which asks at that moment; only an
        // already-running one (its guide long finished) needs us to ask.
        let mut asked_screen_recording = ax || !daemon_already_running;
        loop {
            if let Some(structured) = crate::serve::send_request(&socket, &req)
                .ok()
                .filter(|r| r.ok)
                .and_then(|r| r.result)
                .and_then(|res| res.get("structuredContent").cloned())
            {
                ax = permission_flag(&structured, "accessibility");
                sr = permission_flag(&structured, "screen_recording");
                if ax && sr {
                    break;
                }
            }
            if ax && !sr && !asked_screen_recording {
                asked_screen_recording = true;
                println!("Accessibility is on. Next: Screen Recording.");
                let _ = request_permissions_via_launchservices(false);
            }
            // `send_request` returning None / !ok means the daemon is still
            // gated or briefly unavailable — keep polling.
            if std::time::Instant::now() >= poll_deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        if !(ax && sr) {
            let missing = match (ax, sr) {
                (false, false) => "Accessibility and Screen Recording",
                (false, true) => "Accessibility",
                (true, false) => "Screen Recording",
                (true, true) => unreachable!(),
            };
            println!("\nStill off after 3 minutes: {missing}.");
            println!(
                "Turn on Cua Driver in System Settings \u{2192} Privacy & Security, then \
                 run `{cli_name} permissions grant` again."
            );
            if !sr {
                println!(
                    "If Cua Driver isn't in the Screen & System Audio Recording list, click +, \
                     choose {app_path}, and turn it on."
                );
            }
            process::exit(1);
        }

        println!("\nAccessibility and Screen Recording are on.");
        println!(
            "Last check: macOS may ask whether {0} can take screenshots without \
             showing a picker each time. Click Allow. {0} records screen video only, \
             never audio, and this gives it no access to your browser data.",
            product_name()
        );
        println!("Taking a test screenshot…");

        let direct_status = request_permissions_via_launchservices(true).ok();
        if let Some((status, error)) = direct_status.as_ref().and_then(|status| {
            status
                .get("direct_capture_verification_error")
                .and_then(|error| error.get("message"))
                .and_then(serde_json::Value::as_str)
                .map(|error| (status, error))
        }) {
            if permission_flag(status, "screen_recording_capturable") {
                eprintln!(
                    "\n❌ Direct capture worked, but its verification could not be recorded: {error}"
                );
            } else {
                eprintln!(
                    "\n❌ Direct capture failed, and the previous verification could not be cleared: {error}"
                );
            }
            process::exit(1);
        }

        if direct_status
            .as_ref()
            .is_some_and(permission_grant_is_ready)
        {
            if let Some(before) = staged_status.as_ref() {
                println!("\n{}", permission_grant_direct_capture_history(before));
            }
            println!("`{cli_name} permissions status` now shows when this check last worked.");
            println!("✅ All set. {} can now use this Mac.", product_name());
            return;
        }

        eprintln!("\n❌ Cua Driver still can't take a screenshot.");
        if direct_status
            .as_ref()
            .is_some_and(permission_grant_needs_direct_capture)
        {
            eprintln!(
                "Screen Recording is on, but the \"screenshots without a picker\" question \
                 was declined or the test screenshot failed."
            );
        }
        eprintln!(
            "In System Settings \u{2192} Privacy & Security \u{2192} Screen & System Audio Recording, \
             turn on {app_name}, then run `{cli_name} permissions grant` again."
        );
        eprintln!("If it's already on, clear macOS's saved answer and try again:");
        eprintln!("  tccutil reset ScreenCapture {bundle_id}");
        eprintln!("  {cli_name} stop");
        eprintln!("  {cli_name} permissions grant");
        process::exit(1);
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("`cua-driver permissions grant` is macOS-only.");
        process::exit(1);
    }
}

/// Print a tool-level error (`isError` result) to stderr and exit 1, so a
/// rejected `config set` never reports success.
fn exit_on_tool_error(result: &serde_json::Value) {
    if result.get("isError").and_then(serde_json::Value::as_bool) != Some(true) {
        return;
    }
    let message = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find_map(|item| item.get("text").and_then(serde_json::Value::as_str))
        })
        .unwrap_or("set_config failed");
    eprintln!("{message}");
    process::exit(1);
}

/// Read JSON from stdin when stdin is a pipe (non-interactive). Returns `None`
/// when stdin is a terminal or the input isn't valid JSON.
/// Matches Swift's "If omitted, reads from stdin when stdin is a pipe."
///
/// Strips a leading UTF-8 BOM (`U+FEFF`, bytes `EF BB BF`) before parsing.
/// Without this, payloads written via PowerShell 5.1's
/// `Set-Content -Encoding utf8` (which silently prepends a BOM) parse as
/// invalid JSON and the call falls through to default-args, producing
/// confusing "Missing required integer field" errors despite the caller
/// having sent a valid-looking payload. See the 2026-05-23 dogfood journal.
fn read_stdin_json() -> Option<serde_json::Value> {
    use std::io::{self, IsTerminal, Read};
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let mut buf = String::new();
    stdin.lock().read_to_string(&mut buf).ok()?;
    let trimmed = buf.trim();
    // U+FEFF is one character (3 bytes UTF-8) — `str::strip_prefix` matches by
    // chars, so a single `'\u{feff}'` is the right comparand.
    let stripped = trimmed.strip_prefix('\u{feff}').unwrap_or(trimmed);
    serde_json::from_str(stripped).ok()
}

fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let flat: String = trimmed
        .split("\n\n")
        .next()
        .unwrap_or(trimmed)
        .split('\n')
        .collect::<Vec<_>>()
        .join(" ");
    let mut sentence = String::new();
    let mut prev = ' ';
    for ch in flat.chars() {
        if (prev == '.' || prev == '?' || prev == '!') && ch == ' ' {
            break;
        }
        sentence.push(ch);
        prev = ch;
    }
    let mut s = sentence.trim().to_string();
    if s.ends_with('.') {
        s.pop();
    }
    s
}
