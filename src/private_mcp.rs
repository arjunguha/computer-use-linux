//! Shared private HTTP display. Never dispatch private actions through desktop tools:
//! their normal fallbacks include the user's seat, clipboard and screen.
use crate::{agent_seat, hyprland_input, x11_display::X11Display};
use anyhow::{ensure, Context, Result};
use base64::Engine;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock},
    tool, tool_handler, tool_router, ServerHandler,
};
use schemars::JsonSchema;
use serde::Deserialize;
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Mutex,
    time::timeout,
};
use x11rb::protocol::{xproto::*, xtest::ConnectionExt as _};

mod accessibility;
mod handoff;
const TIMEOUT: Duration = Duration::from_secs(5);
const SIZE: (i16, i16) = (1280, 800);

struct Authority(PathBuf);
impl Drop for Authority {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn authority() -> Result<(Authority, Vec<u8>)> {
    let mut cookie = vec![0u8; 16];
    getrandom::fill(&mut cookie).map_err(|e| anyhow::anyhow!("{e}"))?;
    let path = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?)
        // Snap's X11 interface permits xauth_* files in the runtime directory.
        .join(format!("xauth_cul_{}", std::process::id()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let file = Authority(path);
    // FamilyWild and empty display number: -displayfd allocates the number later.
    f.write_all(&u16::MAX.to_be_bytes())?;
    for field in [b"".as_slice(), b"", b"MIT-MAGIC-COOKIE-1", &cookie] {
        f.write_all(&(field.len() as u16).to_be_bytes())?;
        f.write_all(field)?;
    }
    Ok((file, cookie))
}

async fn start_display() -> Result<(tokio::process::Child, Private, handoff::Handoff)> {
    let (auth, cookie) = authority()?;
    let mut command = Command::new("Xwayland");
    command
        .env_remove("COMPUTER_USE_LINUX_MCP_TOKEN")
        .env_remove("COMPUTER_USE_LINUX_MCP_TOKEN_FILE")
        .args([
            "-displayfd",
            "1",
            "-geometry",
            &format!("{}x{}", SIZE.0, SIZE.1),
            "-nolisten",
            "tcp",
            "-noreset",
            "-shm",
            "-nokeymap",
            "-auth",
        ])
        .arg(&auth.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let handoff = handoff::Handoff::attach(&mut command)?;
    let mut host = command.spawn()?;
    drop(command);
    let mut out = BufReader::new(host.stdout.take().unwrap()).lines();
    let n: u16 = timeout(TIMEOUT, out.next_line())
        .await??
        .context("Xwayland failed to start")?
        .parse()?;
    let name = format!(":{n}");
    let display = X11Display::connect_named(&name, Instant::now() + TIMEOUT, Some(cookie))?;
    let display = Arc::new(Mutex::new(display));
    let server = Private {
        launcher: Arc::new(Launcher {
            name,
            auth,
            children: Mutex::new(tokio::task::JoinSet::new()),
        }),
        display,
        control: handoff::Control::default(),
    };
    Ok((host, server, handoff))
}

pub(crate) async fn serve(addr: crate::http_listen::Loopback) -> Result<()> {
    let (mut host, server, handoff) = start_display().await?;
    let window = handoff.open(
        server.display.clone(),
        server.control.clone(),
        &server.launcher.name,
    )?;
    // The listener owns the display and child handles even with zero sessions.
    // Each HTTP session clones the same Arcs, including the input mutex.
    let result = tokio::select! {
        result = crate::http_listen::serve_http(move || server.clone(), crate::http_listen::Endpoint::Private(addr)) => result.map(|_| ()),
        _ = host.wait() => return Ok(()),
        result = window => result,
    };
    stop_display(&mut host).await;
    result
}

async fn stop_display(host: &mut tokio::process::Child) {
    // Let Xwayland remove its socket and lock file before kill_on_drop.
    if let Some(pid) = host.id() {
        // SAFETY: this is our unreaped child, so the PID cannot be reused.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        let _ = timeout(Duration::from_secs(1), host.wait()).await;
    }
}

#[derive(Clone)]
struct Private {
    control: handoff::Control,
    launcher: Arc<Launcher>,
    display: Arc<Mutex<X11Display>>,
}

struct Launcher {
    name: String,
    auth: Authority,
    children: Mutex<tokio::task::JoinSet<()>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Launch {
    /// Executable name on PATH or path to an executable.
    program: String,
    /// Literal arguments, one string per argument. No shell expansion.
    #[serde(default)]
    args: Vec<String>,
}

impl Launcher {
    async fn launch(&self, request: Launch) -> Result<u32> {
        ensure!(!request.program.trim().is_empty(), "program is required");
        let mut children = self.children.lock().await;
        while children.try_join_next().is_some() {}
        let mut child = Command::new(&request.program)
            .args(request.args)
            .env_remove("COMPUTER_USE_LINUX_MCP_TOKEN")
            .env_remove("COMPUTER_USE_LINUX_MCP_TOKEN_FILE")
            .env("DISPLAY", &self.name)
            .env("XAUTHORITY", &self.auth.0)
            // Unsetting WAYLAND_DISPLAY alone can default to wayland-0.
            .env("WAYLAND_DISPLAY", "/dev/null")
            .env_remove("WAYLAND_SOCKET")
            .env("GDK_BACKEND", "x11")
            .env("QT_QPA_PLATFORM", "xcb")
            .env("XDG_SESSION_TYPE", "x11")
            .env("MOZ_ENABLE_WAYLAND", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("launching {:?}", request.program))?;
        let pid = child.id().context("missing child PID")?;
        // Reap each app independently. Dropping the set cancels outstanding
        // waits and drops their kill_on_drop child handles.
        children.spawn(async move {
            let _ = child.wait().await;
        });
        Ok(pid)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Activate {
    window_id: u32,
}

fn visible(d: &X11Display, id: Window) -> Result<bool> {
    let attrs = d.conn().get_window_attributes(id)?.reply()?;
    Ok(attrs.map_state == MapState::VIEWABLE
        && attrs.class == WindowClass::INPUT_OUTPUT
        && !attrs.override_redirect)
}

fn private_windows(d: &X11Display) -> Result<serde_json::Value> {
    let c = d.conn();
    let focus = c.get_input_focus()?.reply()?.focus;
    let title = c.intern_atom(true, b"_NET_WM_NAME")?.reply()?.atom;
    let mut windows = Vec::new();
    for id in c.query_tree(d.root())?.reply()?.children.into_iter().rev() {
        // Clients may close a window between QueryTree and a property read.
        if !visible(d, id).unwrap_or(false) {
            continue;
        }
        let Some(g) = c.get_geometry(id)?.reply().ok() else {
            continue;
        };
        let name = [title, AtomEnum::WM_NAME.into()]
            .into_iter()
            .filter(|&a| a != x11rb::NONE)
            .find_map(|a| {
                let r = c
                    .get_property(false, id, a, AtomEnum::ANY, 0, 256)
                    .ok()?
                    .reply()
                    .ok()?;
                (!r.value.is_empty()).then(|| String::from_utf8_lossy(&r.value).into_owned())
            });
        windows.push(
            serde_json::json!({"window_id":id,"title":name,"focused":focus==id,
            "bounds":{"x":g.x,"y":g.y,"width":g.width,"height":g.height}}),
        );
    }
    Ok(serde_json::json!({"windows":windows}))
}

fn activate(d: &X11Display, id: Window) -> Result<()> {
    ensure!(
        d.conn()
            .query_tree(d.root())?
            .reply()?
            .children
            .contains(&id)
            && visible(d, id)?,
        "expected a visible private window from list_windows"
    );
    d.conn()
        .configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?
        .check()?;
    d.conn()
        .set_input_focus(InputFocus::POINTER_ROOT, id, x11rb::CURRENT_TIME)?
        .check()?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Click {
    x: i16,
    y: i16,
    button: Option<Button>,
    click_count: Option<u8>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Button {
    Left,
    Middle,
    Right,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Scroll {
    x: i16,
    y: i16,
    /// Wheel steps, positive down, negative up.
    steps: i16,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Drag {
    start_x: i16,
    start_y: i16,
    end_x: i16,
    end_y: i16,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Text {
    text: String,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Key {
    key: String,
}

fn point(x: i16, y: i16) -> Result<()> {
    ensure!(
        (0..SIZE.0).contains(&x) && (0..SIZE.1).contains(&y),
        "outside private display"
    );
    Ok(())
}
fn motion(d: &X11Display, x: i16, y: i16) -> Result<()> {
    point(x, y)?;
    d.conn()
        .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, d.root(), x, y, 0)?
        .check()?;
    Ok(())
}
fn button(d: &X11Display, code: u8, down: bool) -> Result<()> {
    d.conn()
        .xtest_fake_input(
            if down {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            },
            code,
            0,
            d.root(),
            0,
            0,
            0,
        )?
        .check()?;
    Ok(())
}

fn keys(d: &X11Display, strokes: &[agent_seat::Stroke]) -> Result<()> {
    let plan = agent_seat::private_key_plan(d, strokes)?;
    for codes in plan {
        for (event, code) in codes
            .iter()
            .map(|c| (KEY_PRESS_EVENT, c))
            .chain(codes.iter().rev().map(|c| (KEY_RELEASE_EVENT, c)))
        {
            d.conn()
                .xtest_fake_input(event, *code, 0, d.root(), 0, 0, 0)?;
        }
    }
    d.conn().get_input_focus()?.reply()?;
    Ok(())
}

enum Access {
    Observe,
    Control,
}

fn ok() -> ContentBlock {
    ContentBlock::text("Dispatched to private display.")
}

impl Private {
    async fn run(
        &self,
        access: Access,
        action: impl FnOnce(&X11Display) -> Result<ContentBlock>,
    ) -> CallToolResult {
        let d = self.display.lock().await;
        if matches!(access, Access::Control) && self.control.human() {
            return handoff::paused();
        }
        d.extend_deadline(TIMEOUT);
        match action(&d) {
            Ok(block) => CallToolResult::success(vec![block]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }
}
#[tool_router]
impl Private {
    #[tool(
        description = "Run an executable as the current user on the shared private display. Can execute arbitrary commands. Returns a PID, not a window ID. Use list_windows after startup.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn launch_app(&self, Parameters(request): Parameters<Launch>) -> CallToolResult {
        let _guard = self.display.lock().await;
        if self.control.human() {
            return handoff::paused();
        }
        match self.launcher.launch(request).await {
            Ok(pid) => CallToolResult::structured(serde_json::json!({"pid":pid})),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }

    #[tool(
        description = "List visible private top-level windows in front-to-back order.",
        annotations(read_only_hint = true)
    )]
    async fn list_windows(&self) -> CallToolResult {
        let d = self.display.lock().await;
        d.extend_deadline(TIMEOUT);
        match private_windows(&d) {
            Ok(windows) => CallToolResult::structured(windows),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }

    #[tool(
        description = "Read the AT-SPI tree of one visible private window from list_windows. Returns flat nodes with index, parent_index, depth, role, name, description, text, states, attributes and display-relative bounds. Check truncated before relying on completeness. Pass --force-renderer-accessibility in launch_app args for Electron.",
        annotations(read_only_hint = true)
    )]
    async fn get_accessibility_tree(&self, Parameters(p): Parameters<Activate>) -> CallToolResult {
        match accessibility::snapshot(&self.display, p.window_id).await {
            Ok(tree) => {
                // Avoid duplicating multi-megabyte trees in the text content.
                let mut result = CallToolResult::success(vec![ContentBlock::text(format!(
                    "{} accessibility nodes (truncated={})",
                    tree["nodes"].as_array().unwrap().len(),
                    tree["truncated"]
                ))]);
                result.structured_content = Some(tree);
                result
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        }
    }

    #[tool(description = "Raise and focus a private window from list_windows before typing.")]
    async fn activate_window(&self, Parameters(p): Parameters<Activate>) -> CallToolResult {
        self.run(Access::Control, |d| {
            activate(d, p.window_id)?;
            Ok(ok())
        })
        .await
    }

    #[tool(
        description = "Capture only the private 1280x800 display. Use these pixel coordinates for input.",
        annotations(read_only_hint = true)
    )]
    async fn screenshot(&self) -> CallToolResult {
        self.run(Access::Observe, |d| {
            let image = d.capture_root()?;
            let png = crate::screenshot_impl::encode_rgb_png(image.width, image.height, image.rgb)?;
            Ok(ContentBlock::image(
                base64::engine::general_purpose::STANDARD.encode(png),
                "image/png",
            ))
        })
        .await
    }
    #[tool(description = "Click inside the private display. Defaults to one left click.")]
    async fn click(&self, Parameters(p): Parameters<Click>) -> CallToolResult {
        self.run(Access::Control, |d| {
            let count = p.click_count.unwrap_or(1);
            ensure!((1..=3).contains(&count), "expected 1 to 3 clicks");
            let code = match p.button.unwrap_or(Button::Left) {
                Button::Left => 1,
                Button::Middle => 2,
                Button::Right => 3,
            };
            motion(d, p.x, p.y)?;
            for _ in 0..count {
                button(d, code, true)?;
                button(d, code, false)?;
            }
            Ok(ok())
        })
        .await
    }
    #[tool(description = "Scroll inside the private display by up to 50 wheel steps.")]
    async fn scroll(&self, Parameters(p): Parameters<Scroll>) -> CallToolResult {
        self.run(Access::Control, |d| {
            ensure!(
                (1..=50).contains(&p.steps.unsigned_abs()),
                "expected 1 to 50 steps"
            );
            motion(d, p.x, p.y)?;
            let code = if p.steps > 0 { 5 } else { 4 };
            for _ in 0..p.steps.unsigned_abs() {
                button(d, code, true)?;
                button(d, code, false)?;
            }
            Ok(ok())
        })
        .await
    }
    #[tool(description = "Left-button drag inside the private display.")]
    async fn drag(&self, Parameters(p): Parameters<Drag>) -> CallToolResult {
        self.run(Access::Control, |d| {
            point(p.end_x, p.end_y)?;
            motion(d, p.start_x, p.start_y)?;
            button(d, 1, true)?;
            let drag = (1..=16).try_for_each(|i| {
                motion(
                    d,
                    p.start_x + (p.end_x - p.start_x) * i / 16,
                    p.start_y + (p.end_y - p.start_y) * i / 16,
                )
            });
            button(d, 1, false)?;
            drag?;
            Ok(ok())
        })
        .await
    }
    #[tool(description = "Type up to 4096 bytes on the private keyboard using the X11 keymap.")]
    async fn type_text(&self, Parameters(p): Parameters<Text>) -> CallToolResult {
        self.run(Access::Control, |d| {
            ensure!(p.text.len() <= 4096, "text too long");
            keys(
                d,
                &agent_seat::text_strokes(&p.text).map_err(anyhow::Error::msg)?,
            )?;
            Ok(ok())
        })
        .await
    }
    #[tool(description = "Press a key or chord on the private keyboard, e.g. Return or Ctrl+l.")]
    async fn press_key(&self, Parameters(p): Parameters<Key>) -> CallToolResult {
        self.run(Access::Control, |d| {
            let key = hyprland_input::chord_to_key_press(&p.key).context("unknown key")?;
            keys(
                d,
                &[agent_seat::chord_stroke(&key).map_err(anyhow::Error::msg)?],
            )?;
            Ok(ok())
        })
        .await
    }
}
#[tool_handler]
impl ServerHandler for Private {}

// The private Xauthority file is unique per process.
#[cfg(test)]
static DISPLAY_LOCK: Mutex<()> = Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_router_exposes_only_local_tools() {
        let mut names: Vec<_> = Private::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "activate_window",
                "click",
                "drag",
                "get_accessibility_tree",
                "launch_app",
                "list_windows",
                "press_key",
                "screenshot",
                "scroll",
                "type_text"
            ]
        );
        assert!(serde_json::from_str::<Click>(r#"{"x":1,"y":2,"window_id":12}"#).is_err());
    }

    #[test]
    fn rejects_points_outside_private_pixels() {
        assert!(point(0, 0).is_ok());
        assert!(point(1279, 799).is_ok());
        for (x, y) in [(-1, 0), (0, -1), (1280, 0), (0, 800)] {
            assert!(point(x, y).is_err());
        }
    }
}
