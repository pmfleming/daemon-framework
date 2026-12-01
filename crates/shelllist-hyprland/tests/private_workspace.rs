//! Opt-in installed-compositor acceptance in an isolated nested Wayland session.
use shelllist_hyprland::{
    Client, CompositorEvent, Event, Lua, lua,
    workspace::{self, PinnedState, Window},
};
use std::{
    fs,
    future::Future,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Process {
    fn exited(&mut self) -> bool {
        self.0.try_wait().unwrap().is_some()
    }
}
fn spawn(binary: &Path, args: &[&str], runtime: &Path, display: &str, log: &str) -> Process {
    let file = fs::File::create(runtime.join(log)).unwrap();
    Process(
        Command::new(binary)
            .args(args)
            .env("XDG_RUNTIME_DIR", runtime)
            .env("XDG_CONFIG_HOME", runtime)
            .env("XDG_CACHE_HOME", runtime.join("cache"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", runtime.display()),
            )
            .env("WAYLAND_DISPLAY", display)
            .env_remove("DISPLAY")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .env_remove("NOTIFY_SOCKET")
            .env("AQ_DRM_DEVICES", "/dev/null")
            .env("LIBSEAT_BACKEND", "noop")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "gles2")
            .env("HYPRLAND_NO_SD_NOTIFY", "1")
            .env("HYPRLAND_NO_SD_VARS", "1")
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap(),
    )
}

/// Probe up to `attempts` times, sleeping `interval` after each miss.
async fn poll<T, F: Future<Output = Option<T>>>(
    attempts: usize,
    interval: Duration,
    mut probe: impl FnMut() -> F,
) -> Option<T> {
    for _ in 0..attempts {
        if let Some(found) = probe().await {
            return Some(found);
        }
        tokio::time::sleep(interval).await;
    }
    None
}

fn wayland_socket(root: &Path, accept: impl Fn(&str) -> bool) -> Option<String> {
    fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| !n.ends_with(".lock") && accept(n))
}

/// The nested parent display: an existing one, or a private sway/weston.
async fn parent_display(root: &Path, weston: &Path) -> (Option<Process>, String) {
    let parent_config = root.join("parent.conf");
    fs::write(&parent_config, "output HEADLESS-1 mode 1280x720\n").unwrap();
    if let Ok(display) = std::env::var("WORKSPACE_TEST_PARENT_DISPLAY") {
        return (None, display);
    }
    let mut parent = match std::env::var_os("WORKSPACE_TEST_SWAY").map(PathBuf::from) {
        Some(sway) => spawn(
            &sway,
            &[
                "--config",
                parent_config.to_str().unwrap(),
                "--unsupported-gpu",
            ],
            root,
            "unavailable",
            "parent.log",
        ),
        None => spawn(
            &weston.join("bin/weston"),
            &[
                "--backend=headless",
                "--renderer=gl",
                "--socket=workspace-parent",
                "--no-config",
                "--shell=kiosk-shell.so",
                "--idle-time=0",
            ],
            root,
            "unavailable",
            "parent.log",
        ),
    };
    let display = poll(100, Duration::from_millis(100), || {
        assert!(!parent.exited(), "parent exited; see parent.log");
        let found = wayland_socket(root, |n| {
            n.starts_with("wayland-") || n == "workspace-parent"
        });
        async move { found }
    })
    .await
    .expect("parent socket");
    (Some(parent), display)
}

async fn private_client(root: &Path, compositor: &mut Process) -> Client {
    poll(150, Duration::from_millis(100), || {
        assert!(!compositor.exited(), "Hyprland exited; see hyprland.log");
        let instances: Vec<String> = fs::read_dir(root.join("hypr"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        async move {
            for instance in instances {
                let probe = Client::new(root.into(), Some(instance));
                if probe.request_exact("j/monitors").await.is_ok() {
                    return Some(probe);
                }
            }
            None
        }
    })
    .await
    .expect("private Hyprland IPC did not start")
}

async fn mapped_window(client: &Client, app: &Process, interval: Duration) -> Option<Window> {
    let pid = app.0.id();
    poll(100, interval, || async move {
        workspace::snapshot(client)
            .await
            .unwrap()
            .windows
            .into_iter()
            .find(|w| w.pid == pid && w.mapped)
    })
    .await
}

async fn wait_exit(app: &mut Process, interval: Duration) -> bool {
    poll(100, interval, || {
        let exited = app.exited().then_some(());
        async move { exited }
    })
    .await
    .is_some()
}

async fn run(client: &Client, source: anyhow::Result<Lua>) {
    workspace::execute(client, &source.unwrap()).await.unwrap();
}

async fn rejects(client: &Client, source: anyhow::Result<Lua>) -> bool {
    workspace::execute(client, &source.unwrap()).await.is_err()
}

async fn pinned(client: &Client, token: &str, window: &Window, workspace: i64) -> PinnedState {
    workspace::pinned_state(client, token, &window.address, window.pid, workspace)
        .await
        .unwrap()
}

async fn snapshot(client: &Client) -> workspace::Snapshot {
    workspace::snapshot(client).await.unwrap()
}

#[tokio::test]
#[ignore = "requires WORKSPACE_TEST_WESTON, WORKSPACE_TEST_HYPRLAND and a nested renderer"]
async fn installed_compositor_rejects_moved_targets_and_normally_closes_matching_window() {
    let weston = PathBuf::from(std::env::var("WORKSPACE_TEST_WESTON").unwrap());
    let hyprland = PathBuf::from(std::env::var("WORKSPACE_TEST_HYPRLAND").unwrap());
    let root = tempfile::Builder::new()
        .prefix("ws-")
        .tempdir_in("/tmp")
        .unwrap()
        .keep();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    eprintln!("private compositor evidence: {}", root.display());
    let (_parent, parent_display) = parent_display(&root, &weston).await;
    let config = root.join("hyprland.lua");
    fs::write(
        &config,
        "-- Private workspace acceptance. No user includes or startup commands.\n",
    )
    .unwrap();
    let mut compositor = spawn(
        &hyprland,
        &["--config", config.to_str().unwrap()],
        &root,
        &parent_display,
        "hyprland.log",
    );
    let client = private_client(&root, &mut compositor).await;
    compile_builders_without_effects(&client).await;
    let (event_sender, mut event_receiver) = tokio::sync::mpsc::channel(1024);
    let event_task = tokio::spawn(client.clone().watch_events(event_sender));
    assert!(
        matches!(event_receiver.recv().await, Some(Event::Connected { instance }) if Some(instance.as_str()) == client.instance_signature().unwrap())
    );
    let initial = snapshot(&client).await;
    assert!(!initial.monitors.is_empty());
    let monitor = &initial.monitors[0];
    run(
        &client,
        workspace::focus_local(&monitor.name, monitor.active_workspace.id.unwrap(), 6, true),
    )
    .await;
    let display = wayland_socket(&root, |n| n.starts_with("wayland-") && n != parent_display)
        .expect("private Wayland socket");
    let flower = |log: &str| spawn(&weston.join("bin/weston-flower"), &[], &root, &display, log);

    let mut app = flower("window.log");
    let target = mapped_window(&client, &app, Duration::from_millis(100))
        .await
        .expect("test window did not map");
    let (address, pid) = (target.address.as_str(), target.pid);
    assert_eq!(target.workspace.id, Some(6));
    let pinned_close = workspace::pinned_snapshot(&client, &monitor.name, 6, "probe-1")
        .await
        .unwrap();
    assert!(pinned_close.windows.iter().any(|w| w.address == address));
    let token = format!("probe-1-{address}");
    run(
        &client,
        workspace::move_local(address, pid, 6, 7, &monitor.name),
    )
    .await;
    let focused = snapshot(&client).await;
    assert_eq!(
        focused
            .monitors
            .iter()
            .find(|m| m.focused)
            .unwrap()
            .active_workspace
            .id,
        Some(6),
        "silent placement must not follow the moved active window"
    );
    assert!(rejects(&client, workspace::close_pinned(&token, address, pid, 6)).await);
    assert!(!app.exited());
    for token in ["retained-ref", "acceptance-one-a", "acceptance-two-a"] {
        run(&client, workspace::pin_window(token, address, pid, 7)).await;
    }
    run(&client, workspace::release_prefix("acceptance-one-")).await;
    for (token, workspace, state) in [
        ("acceptance-one-a", 7, PinnedState::Lost),
        ("acceptance-two-a", 7, PinnedState::Present),
        ("retained-ref", 6, PinnedState::Moved),
    ] {
        assert_eq!(pinned(&client, token, &target, workspace).await, state);
    }
    run(&client, workspace::release_window("acceptance-two-a")).await;
    run(&client, workspace::close_pinned(&token, address, pid, 7)).await;
    assert!(
        wait_exit(&mut app, Duration::from_millis(50)).await,
        "normal close was not observed"
    );
    assert!(rejects(&client, workspace::close_pinned(&token, address, pid, 7)).await);
    assert_eq!(
        pinned(&client, "retained-ref", &target, 7).await,
        PinnedState::Gone
    );

    let mut replacement = flower("replacement.log");
    let candidate = mapped_window(&client, &replacement, Duration::from_millis(20))
        .await
        .expect("replacement did not map");
    run(
        &client,
        workspace::replace_pinned("retained-ref", address, &candidate, 7, &monitor.name),
    )
    .await;
    assert_eq!(
        pinned(&client, "retained-ref", &candidate, 7).await,
        PinnedState::Present
    );
    let follow =
        || workspace::follow_window(&candidate.address, candidate.pid, 7, &monitor.name, 6);
    run(&client, follow()).await;
    assert!(
        rejects(&client, follow()).await,
        "stale follow intent must fail"
    );
    run(
        &client,
        workspace::close_pinned("retained-ref", &candidate.address, candidate.pid, 7),
    )
    .await;
    wait_exit(&mut replacement, Duration::from_millis(20)).await;
    assert!(replacement.exited());

    run(&client, lua::focus_workspace(6, false)).await;
    assert_eq!(
        client
            .request_exact("output create headless")
            .await
            .unwrap()
            .trim(),
        "ok"
    );
    let mut snapshot_now = snapshot(&client).await;
    for _ in 0..50 {
        if snapshot_now.monitors.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        snapshot_now = snapshot(&client).await;
    }
    let monitor_named = |pick: &dyn Fn(&str) -> bool| {
        snapshot_now
            .monitors
            .iter()
            .find(|m| pick(&m.name))
            .unwrap()
    };
    let other = monitor_named(&|name| name != monitor.name);
    let source = monitor_named(&|name| name == monitor.name);
    assert!(
        rejects(
            &client,
            workspace::focus_local(
                &other.name,
                other.active_workspace.id.unwrap(),
                source.active_workspace.id.unwrap(),
                true
            )
        )
        .await
    );
    let before_focus = snapshot_now
        .monitors
        .iter()
        .find(|m| m.focused)
        .unwrap()
        .name
        .clone();
    run(
        &client,
        workspace::focus_local(&other.name, other.active_workspace.id.unwrap(), 8, false),
    )
    .await;
    let after = snapshot(&client).await;
    assert_eq!(
        after.monitors.iter().find(|m| m.focused).unwrap().name,
        before_focus
    );
    assert_eq!(
        after
            .monitors
            .iter()
            .find(|m| m.name == other.name)
            .unwrap()
            .active_workspace
            .id,
        Some(8)
    );

    // Real special workspaces must remain readable on 0.57, where id is absent.
    toggle_special(&client, "ipc-probe").await;
    let special = snapshot(&client).await;
    assert!(
        special
            .workspaces
            .iter()
            .any(|w| w.id.is_none_or(|id| id < 0))
    );
    assert!(!client.work_areas().await.unwrap().is_empty());
    let special_app = flower("special.log");
    let window = mapped_window(&client, &special_app, Duration::from_millis(20))
        .await
        .expect("special application did not map");
    run(&client, lua::move_window(&window.address, "6")).await;
    run(
        &client,
        lua::move_window(&window.address, "special:ipc-probe"),
    )
    .await;
    let observed = snapshot(&client).await;
    let moved = observed
        .windows
        .iter()
        .find(|w| w.pid == special_app.0.id())
        .unwrap();
    assert!(moved.workspace.special);
    assert_eq!(moved.workspace.id, None);
    let status = client.status().await.unwrap();
    assert!(status.workspaces.iter().any(|w| w.id.is_none()));
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match event_receiver.recv().await.unwrap() {
                Event::Compositor(CompositorEvent::WindowMoved { workspace, .. })
                    if workspace.special =>
                {
                    break;
                }
                Event::Compositor(CompositorEvent::Malformed { name, data }) => {
                    panic!("malformed live event {name}>>{data}")
                }
                Event::Lagged => panic!("acceptance event capture overflowed"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    // Capture a real named regular workspace: 0.57 gives it an address but no id.
    toggle_special(&client, "ipc-probe").await;
    let raw_events = tokio::net::UnixStream::connect(
        root.join("hypr")
            .join(client.instance_signature().unwrap().unwrap())
            .join(".socket2.sock"),
    )
    .await
    .unwrap();
    run(
        &client,
        lua::move_window(&window.address, "name:ipc-review"),
    )
    .await;
    run(&client, lua::focus_window(&window.address)).await;
    let named = client.active_workspace().await.unwrap();
    assert_eq!(named.id, None);
    assert!(!named.special);
    assert_eq!(named.address.as_deref(), Some("ipc-review"));
    assert_eq!(named.selector().unwrap(), "name:ipc-review");
    let observed = snapshot(&client).await;
    assert!(
        observed
            .workspaces
            .iter()
            .any(|w| w.address == named.address && w.id.is_none() && !w.special)
    );
    assert!(
        observed
            .monitors
            .iter()
            .any(|m| m.active_workspace == named)
    );
    assert!(!client.work_areas().await.unwrap().is_empty());
    assert!(
        rejects(
            &client,
            workspace::pin_window("named-must-not-pin", &window.address, window.pid, 6)
        )
        .await
    );
    capture_named_state(&client, &root).await;
    let moves = named_moves(raw_events, &named).await;
    fs::write(root.join("named-events.txt"), moves.join("\n") + "\n").unwrap();
    drop(event_receiver);
    event_task.await.unwrap();
}

async fn capture_named_state(client: &Client, root: &Path) {
    let mut capture = serde_json::Map::new();
    let json = |reply: String| serde_json::from_str::<serde_json::Value>(&reply).unwrap();
    for key in [
        "monitors",
        "workspaces",
        "clients",
        "activeworkspace",
        "activewindow",
        "workspacerules",
    ] {
        let reply = client.request_exact(&format!("j/{key}")).await.unwrap();
        capture.insert(key.into(), json(reply));
    }
    let gaps = client
        .request_exact("j/getoption general:gaps_out")
        .await
        .unwrap();
    capture.insert("gaps".into(), json(gaps));
    fs::write(
        root.join("named.json"),
        serde_json::to_string_pretty(&capture).unwrap(),
    )
    .unwrap();
}

/// Both raw move events must name the id-less named workspace.
async fn named_moves(
    raw_events: tokio::net::UnixStream,
    named: &workspace::WorkspaceRef,
) -> Vec<String> {
    use tokio::io::AsyncBufReadExt;
    let mut raw_events = tokio::io::BufReader::new(raw_events).lines();
    let mut moves = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while moves.len() < 2 {
            let line = raw_events.next_line().await.unwrap().unwrap();
            if !(line.starts_with("movewindow>>") || line.starts_with("movewindowv2>>")) {
                continue;
            }
            let CompositorEvent::WindowMoved { workspace, .. } = CompositorEvent::parse(&line)
            else {
                panic!("malformed live named move: {line}")
            };
            assert_eq!(workspace.id, None);
            assert!(!workspace.special);
            assert_eq!(workspace.address, named.address);
            moves.push(line);
        }
    })
    .await
    .unwrap();
    moves
}

// Acceptance-only API: a rename must fail this gate, not every production mutation.
async fn toggle_special(client: &Client, name: &str) {
    let name = workspace::quote(name).unwrap();
    shelllist_hyprland::ack(&client.request_exact(&format!(
        "eval assert(type(hl.dsp.workspace.toggle_special)=='function'); local r=hl.dispatch(hl.dsp.workspace.toggle_special({name})); assert(r.ok,r.error)"
    )).await.unwrap()).unwrap();
}

async fn compile_builders_without_effects(client: &Client) {
    use shelllist_hyprland::{
        lua,
        monitor::{self, Mode, Position, Rule},
    };
    assert_eq!(client.capabilities().await.unwrap().version, "0.57.1");
    let before = client
        .request_exact("[[BATCH]]j/workspaces;j/clients")
        .await
        .unwrap();
    let window = workspace::Window {
        address: "0x456".into(),
        pid: 42,
        workspace: workspace::WorkspaceRef {
            id: Some(6),
            ..Default::default()
        },
        ..Default::default()
    };
    let sources = [
        lua::focus_workspace(6, true).unwrap(),
        lua::focus_window("0x123").unwrap(),
        lua::close_window("0x123").unwrap(),
        lua::move_window("0x123", "6").unwrap(),
        lua::configure(&std::collections::BTreeMap::from([(
            "cursor:no_warps".into(),
            serde_json::json!(true),
        )]))
        .unwrap(),
        monitor::command("TEST-1", Rule::Disable).unwrap(),
        monitor::command(
            "TEST-1",
            Rule::Enable {
                mode: Mode::Exact("1920x1080@60"),
                position: Position::Exact { x: 0, y: 0 },
                scale: 1.0,
                transform: Some(0),
                mirror: "",
            },
        )
        .unwrap(),
        workspace::focus_window("0x123", 42, 6).unwrap(),
        workspace::follow_window("0x123", 42, 6, "TEST-1", 1).unwrap(),
        workspace::pin_window("compile-only", "0x123", 42, 6).unwrap(),
        workspace::close_pinned("compile-only", "0x123", 42, 6).unwrap(),
        workspace::release_window("compile-only").unwrap(),
        workspace::release_prefix("compile-").unwrap(),
        workspace::replace_pinned("compile-only", "0x123", &window, 7, "TEST-1").unwrap(),
        workspace::select_local("TEST-1", 1, 6, true, false).unwrap(),
        workspace::select_local("TEST-1", 1, 6, false, true).unwrap(),
        workspace::focus_local("TEST-1", 1, 6, true).unwrap(),
        workspace::guarded_move("0x123", 42, 6, 7).unwrap(),
        workspace::move_local("0x123", 42, 6, 7, "TEST-1").unwrap(),
    ];
    for source in sources {
        let quoted = serde_json::to_string(&source.to_string()).unwrap();
        shelllist_hyprland::ack(
            &client
                .request_exact(&format!("eval assert(load({quoted}))"))
                .await
                .unwrap(),
        )
        .unwrap();
    }
    for dispatcher in [
        "hl.dsp.focus({workspace=6})",
        "hl.dsp.window.move({workspace=6,window='address:0x123'})",
        "hl.dsp.window.close({window='address:0x123'})",
        "hl.dsp.workspace.toggle_special('compile-only')",
    ] {
        shelllist_hyprland::ack(
            &client
                .request_exact(&format!("eval return {dispatcher}"))
                .await
                .unwrap(),
        )
        .unwrap();
    }
    assert_eq!(
        client
            .request_exact("[[BATCH]]j/workspaces;j/clients")
            .await
            .unwrap(),
        before,
        "compile/constructor checks dispatched effects"
    );
}
