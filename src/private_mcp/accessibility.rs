//! Window-scoped reads on the shared accessibility bus. X-Resource reports
//! the kernel peer PID, unlike the client-supplied _NET_WM_PID property.
use super::{visible, X11Display, TIMEOUT};
use crate::atspi_tree_impl::{connect, is_window_role, object_ref_pid};
use anyhow::{ensure, Context, Result};
use atspi::{ObjectRefOwned as Object, StateSet};
use atspi_connection::AccessibilityConnection;
use futures_util::{stream, StreamExt};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    time::Duration,
};
use tokio::{sync::Mutex, time::timeout};
use x11rb::protocol::{
    res::{ClientIdMask, ClientIdSpec, ConnectionExt as _},
    xproto::ConnectionExt as _,
};
use zbus::{
    fdo::DBusProxy,
    zvariant::{DynamicType, OwnedValue, Type},
    Connection,
};

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const LIMIT: usize = 32768;
const PARALLEL: usize = 16;
type Rect = (i32, i32, i32, i32);

#[derive(PartialEq)]
struct Target {
    pid: u32,
    rect: Rect,
}

async fn target(display: &Mutex<X11Display>, id: u32) -> Result<Target> {
    let d = display.lock().await;
    d.extend_deadline(TIMEOUT);
    let c = d.conn();
    ensure!(
        c.query_tree(d.root())?.reply()?.children.contains(&id) && visible(&d, id)?,
        "expected a visible private window from list_windows"
    );
    let g = c.get_geometry(id)?.reply()?;
    let ids = c
        .res_query_client_ids(&[ClientIdSpec {
            client: id,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        }])?
        .reply()?;
    let pid = ids
        .ids
        .iter()
        .find(|v| v.spec.mask == ClientIdMask::LOCAL_CLIENT_PID)
        .and_then(|v| v.value.first())
        .copied()
        .filter(|pid| *pid > 0)
        .context("X-Resource cannot identify the private window owner")?;
    Ok(Target {
        pid,
        rect: (g.x.into(), g.y.into(), g.width.into(), g.height.into()),
    })
}

fn flatpak_instance(pid: u32) -> Option<String> {
    let info = fs::read_to_string(format!("/proc/{pid}/root/.flatpak-info")).ok()?;
    let id = info
        .lines()
        .find_map(|line| line.strip_prefix("instance-id="))?;
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let group = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    group
        .trim_end()
        .ends_with(&format!("-{id}.scope"))
        .then_some(group)
}

fn owns_bus(pid: u32, peer: u32) -> bool {
    if pid == peer {
        return true;
    }
    // Flatpak runs xdg-dbus-proxy alongside the app in the same instance.
    fs::read_link(format!("/proc/{peer}/exe")).is_ok_and(|path| path.ends_with("xdg-dbus-proxy"))
        && flatpak_instance(pid).is_some_and(|group| Some(group) == flatpak_instance(peer))
}

async fn call<T: DeserializeOwned + Type>(
    c: &Connection,
    o: &Object,
    iface: &str,
    method: &str,
    args: &(impl Serialize + DynamicType + Sync),
) -> Result<T> {
    let dest = o.name_as_str().context("missing AT-SPI destination")?;
    Ok(
        c.call_method(Some(dest), o.path_as_str(), Some(iface), method, args)
            .await?
            .body()
            .deserialize()?,
    )
}

async fn extents(c: &Connection, o: &Object) -> Result<Rect> {
    call(c, o, "org.a11y.atspi.Component", "GetExtents", &(0u32,)).await
}

async fn window(bus: &AccessibilityConnection, t: &Target) -> Result<Object> {
    let c = bus.connection();
    let dbus = DBusProxy::new(c).await?;
    let apps = bus
        .root_accessible_on_registry()
        .await?
        .get_children()
        .await?;
    let mut candidates = Vec::new();
    // Drain all PID queries before issuing more calls. An unpolled zbus
    // receiver can otherwise stall the shared reply queue.
    let roots = stream::iter(apps)
        .map(|app| {
            let dbus = &dbus;
            async move {
                let pid = object_ref_pid(Some(dbus), &app).await?;
                owns_bus(t.pid, pid).then_some(app)
            }
        })
        .buffer_unordered(PARALLEL)
        .collect::<Vec<_>>()
        .await;
    for app in roots.into_iter().flatten() {
        let children: Vec<Object> = call(c, &app, ACCESSIBLE, "GetChildren", &()).await?;
        for obj in children {
            if obj.name() != app.name() {
                continue;
            }
            if extents(c, &obj).await.ok() != Some(t.rect) {
                continue;
            }
            let role: String = call(c, &obj, ACCESSIBLE, "GetRoleName", &()).await?;
            if is_window_role(&role) {
                candidates.push(obj)
            }
        }
    }
    ensure!(candidates.len()==1,"expected one AT-SPI window matching the private owner and bounds, found {}. Wait for startup or launch Electron with --force-renderer-accessibility",candidates.len());
    Ok(candidates.pop().unwrap())
}

type Props = HashMap<String, OwnedValue>;
type Attributes = HashMap<String, String>;

async fn read(
    c: &Connection,
    o: &Object,
    parent: Option<&Object>,
) -> Result<(Value, Vec<Object>, bool)> {
    let (props, role, states, rect) = tokio::join!(
        call::<Props>(
            c,
            o,
            "org.freedesktop.DBus.Properties",
            "GetAll",
            &(ACCESSIBLE,)
        ),
        call::<String>(c, o, ACCESSIBLE, "GetRoleName", &()),
        call::<StateSet>(c, o, ACCESSIBLE, "GetState", &()),
        extents(c, o),
    );
    let mut props = props?;
    if let Some(parent) = parent {
        let (bus, path): (String, zbus::zvariant::OwnedObjectPath) = props
            .remove("Parent")
            .context("missing parent")?
            .try_into()?;
        ensure!(
            Some(bus.as_str()) == parent.name_as_str() && path.as_str() == parent.path_as_str(),
            "AT-SPI parent changed"
        );
    }
    let string = |k: &str| {
        props
            .get(k)
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or_default()
            .to_owned()
    };
    let name = string("Name");
    let description = string("Description");
    let count = props
        .remove("ChildCount")
        .and_then(|v| i32::try_from(v).ok());
    let attrs = props
        .remove("Attributes")
        .and_then(|v| Attributes::try_from(v).ok());
    let role = role?;
    let states = states?
        .iter()
        .map(|s| s.to_static_str())
        .collect::<Vec<_>>();
    let (children, attrs, text) = tokio::join!(
        async {
            if count == Some(0) {
                Ok(vec![])
            } else {
                call::<Vec<Object>>(c, o, ACCESSIBLE, "GetChildren", &()).await
            }
        },
        async {
            if let Some(a) = attrs {
                Ok(a)
            } else {
                call::<Attributes>(c, o, ACCESSIBLE, "GetAttributes", &()).await
            }
        },
        async {
            if role == "password text" {
                Ok(String::new())
            } else {
                call::<String>(c, o, "org.a11y.atspi.Text", "GetText", &(0i32, -1i32)).await
            }
        },
    );
    let children = children?;
    let incomplete = count.is_some_and(|n| n >= 0 && n as usize != children.len());
    let bounds = rect
        .ok()
        .filter(|(x, y, w, h)| *x != i32::MIN && *y != i32::MIN && *w >= 0 && *h >= 0)
        .map(|(x, y, width, height)| json!({"x":x,"y":y,"width":width,"height":height}));
    Ok((
        json!({"role":role,"name":name,"description":description,"states":states,"bounds":bounds,"attributes":attrs.unwrap_or_default(),"text":text.unwrap_or_default()}),
        children,
        incomplete,
    ))
}

async fn walk(c: &Connection, root: &Object, id: u32) -> Result<Value> {
    // Breadth-first batches keep sibling order and never recurse on the stack.
    let mut level = vec![(root.clone(), None::<usize>)];
    let mut objects = vec![];
    let mut seen = HashSet::from([root.clone()]);
    let mut nodes = vec![];
    let mut truncated = false;
    let mut depth = 0;
    while !level.is_empty() {
        let rows = stream::iter(level)
            .map(|(o, parent)| {
                let expected = parent.map(|p| &objects[p]);
                async move {
                    let result = read(c, &o, expected).await;
                    (o, parent, result)
                }
            })
            .buffered(PARALLEL)
            .collect::<Vec<_>>()
            .await;
        level = vec![];
        for (o, parent, result) in rows {
            let (mut node, children, partial) = match result {
                Ok(row) => row,
                Err(e) if parent.is_none() => return Err(e),
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            truncated |= partial;
            let index = nodes.len();
            node["index"] = json!(index);
            node["parent_index"] = json!(parent);
            node["depth"] = json!(depth);
            nodes.push(node);
            objects.push(o);
            for child in children {
                if seen.len() >= LIMIT || child.name() != root.name() || !seen.insert(child.clone())
                {
                    truncated = true;
                    continue;
                }
                level.push((child, Some(index)));
            }
        }
        depth += 1;
    }
    let mut output = json!({"window_id":id,"truncated":truncated});
    output["nodes"] = Value::Array(nodes);
    Ok(output)
}

pub(super) async fn snapshot(display: &Mutex<X11Display>, id: u32) -> Result<Value> {
    let before = target(display, id).await?;
    timeout(Duration::from_secs(45), async {
        let bus = connect().await?;
        let root = window(&bus, &before).await?;
        let tree = walk(bus.connection(), &root, id).await?;
        ensure!(
            target(display, id).await? == before && window(&bus, &before).await? == root,
            "private window changed while reading AT-SPI"
        );
        Ok(tree)
    })
    .await
    .context("AT-SPI snapshot timed out")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_mcp::{start_display, stop_display, Launch, DISPLAY_LOCK};

    #[tokio::test]
    #[ignore = "requires Xwayland, zenity and a desktop accessibility bus"]
    async fn same_title_and_position_are_not_window_identity() -> Result<()> {
        let _guard = DISPLAY_LOCK.lock().await;
        let (mut host, server, _bridge) = start_display().await?;
        assert!(snapshot(&server.display, 0).await.is_err());
        // Two real GTK dialogs have the same title, geometry and position.
        // Each read must return only the text from the selected process.
        let mut ids = vec![];
        for label in ["Private A", "Private B"] {
            server
                .launcher
                .launch(Launch {
                    program: "zenity".into(),
                    args: vec![
                        "--info".into(),
                        "--title=Same".into(),
                        format!("--text={label}"),
                    ],
                })
                .await?;
            let id = timeout(Duration::from_secs(8), async {
                loop {
                    let windows = server.list_windows().await.structured_content.unwrap();
                    for window in windows["windows"].as_array().unwrap() {
                        let id = window["window_id"].as_u64().unwrap() as u32;
                        if !ids.contains(&id) && snapshot(&server.display, id).await.is_ok() {
                            return id;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await?;
            ids.push(id);
        }
        for (i, id) in ids.into_iter().enumerate() {
            let tree = snapshot(&server.display, id).await?;
            assert_eq!(tree["window_id"], id);
            assert_eq!(tree["truncated"], false);
            let nodes = tree["nodes"].as_array().unwrap();
            assert_eq!(nodes[0]["name"], "Same");
            assert!(nodes[0]["parent_index"].is_null());
            for (index, node) in nodes.iter().enumerate() {
                assert_eq!(node["index"], index);
                if index > 0 {
                    let parent = node["parent_index"].as_u64().unwrap() as usize;
                    assert!(parent < index);
                    assert_eq!(node["depth"], nodes[parent]["depth"].as_u64().unwrap() + 1);
                }
            }
            assert_eq!(tree.to_string().contains("Private A"), i == 0);
            assert_eq!(tree.to_string().contains("Private B"), i == 1);
        }
        stop_display(&mut host).await;
        Ok(())
    }
}
