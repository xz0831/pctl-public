//! Read-only binding of an owned X11 terminal to its actual AT-SPI widget.
use anyhow::{Context, Result, bail, ensure};
use std::time::Duration;
use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt, Window},
};
use zbus::{OwnedObjectPath, Proxy};

type Node = (String, OwnedObjectPath);
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";

pub struct Tracker {
    bus: zbus::Connection,
    terminal: Node,
    frame: Node,
    pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Measured {
    pub origin: (i32, i32),
    pub cell: (u16, u16),
    pub grid: (u16, u16),
    pub visible: bool,
}

fn ancestor(wanted: u32) -> Result<bool> {
    let mut pid = std::process::id();
    for _ in 0..128 {
        if pid == wanted {
            return Ok(true);
        }
        if pid <= 1 {
            return Ok(false);
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let fields = stat.rsplit_once(')').context("invalid process stat")?.1;
        pid = fields
            .split_whitespace()
            .nth(1)
            .context("no parent pid")?
            .parse()?;
    }
    Ok(false)
}

async fn proxy<'a>(
    bus: &'a zbus::Connection,
    node: &'a Node,
    interface: &'a str,
) -> Result<Proxy<'a>> {
    Ok(Proxy::new(bus, node.0.as_str(), node.1.as_str(), interface).await?)
}

async fn children(bus: &zbus::Connection, node: &Node) -> Result<Vec<Node>> {
    Ok(proxy(bus, node, ACCESSIBLE)
        .await?
        .call("GetChildren", &())
        .await?)
}

async fn extents(bus: &zbus::Connection, node: &Node) -> Result<(i32, i32, i32, i32)> {
    Ok(proxy(bus, node, COMPONENT)
        .await?
        .call("GetExtents", &(0u32,))
        .await?)
}

fn window_rect<C: Connection>(conn: &C, window: Window) -> Result<(i32, i32, i32, i32)> {
    let g = conn.get_geometry(window)?.reply()?;
    let t = conn.translate_coordinates(window, g.root, 0, 0)?.reply()?;
    Ok((
        i32::from(t.dst_x),
        i32::from(t.dst_y),
        i32::from(g.width),
        i32::from(g.height),
    ))
}

impl Tracker {
    pub fn bind<C: Connection>(conn: &C, window: Window, marker: &str) -> Result<Self> {
        let atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        let pid = conn
            .get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)?
            .reply()?
            .value32()
            .and_then(|mut v| v.next())
            .context("parent has no PID")?;
        ensure!(ancestor(pid)?, "X11 parent process is not an ancestor");
        let rect = window_rect(conn, window)?;
        zbus::block_on(async {
            let session = zbus::connection::Builder::session()
                .method_timeout(Duration::from_millis(250))
                .build()
                .await?;
            let address: String =
                Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
                    .await?
                    .call("GetAddress", &())
                    .await?;
            let bus = zbus::connection::Builder::address(address.as_str())
                .method_timeout(Duration::from_millis(250))
                .build()
                .await?;
            let root = (
                "org.a11y.atspi.Registry".into(),
                OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root")?,
            );
            let daemon = Proxy::new(
                &bus,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            )
            .await?;
            let mut terminals = vec![];
            let mut frames = 0;
            let mut frame = None;
            for app in children(&bus, &root).await? {
                let app_pid: u32 = daemon
                    .call("GetConnectionUnixProcessID", &(app.0.as_str(),))
                    .await?;
                if app_pid != pid {
                    continue;
                }
                let mut stack = vec![(app, false)];
                let mut visited = 0;
                while let Some((node, in_frame)) = stack.pop() {
                    visited += 1;
                    ensure!(visited <= 256, "terminal accessibility tree too large");
                    let role: u32 = proxy(&bus, &node, ACCESSIBLE)
                        .await?
                        .call("GetRole", &())
                        .await?;
                    let matching_frame =
                        !in_frame && role == 23 && extents(&bus, &node).await? == rect;
                    frames += usize::from(matching_frame);
                    if matching_frame {
                        frame = Some(node.clone());
                    }
                    let matches = in_frame || matching_frame;
                    if role == 60 && matches {
                        terminals.push(node);
                        continue;
                    }
                    stack.extend(
                        children(&bus, &node)
                            .await?
                            .into_iter()
                            .map(|n| (n, matches)),
                    );
                }
            }
            ensure!(frames == 1, "X11 terminal frame geometry is ambiguous");
            let until = std::time::Instant::now() + Duration::from_millis(750);
            let terminal = loop {
                let mut identified = vec![];
                for node in &terminals {
                    let text: String = proxy(&bus, node, TEXT)
                        .await?
                        .call("GetText", &(0i32, 512i32))
                        .await?;
                    if text.contains(marker) {
                        identified.push(node.clone());
                    }
                }
                if identified.len() == 1 {
                    break identified.remove(0);
                }
                ensure!(
                    identified.is_empty() && std::time::Instant::now() < until,
                    "could not uniquely identify this tty in the X11 frame"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            drop(daemon);
            Ok(Self {
                bus,
                terminal,
                frame: frame.context("no matching X11 terminal frame")?,
                pid,
            })
        })
    }

    pub fn measure<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        cols: u16,
        rows: u16,
    ) -> Result<Measured> {
        ensure!(ancestor(self.pid)?, "terminal process ancestry changed");
        let parent = window_rect(conn, window)?;
        zbus::block_on(async {
            let mut owner = self.terminal.clone();
            for depth in 0..32 {
                let accessible = proxy(&self.bus, &owner, ACCESSIBLE).await?;
                let role: u32 = accessible.call("GetRole", &()).await?;
                if role == 23 {
                    ensure!(owner == self.frame, "terminal moved to another frame");
                    ensure!(
                        extents(&self.bus, &owner).await? == parent,
                        "terminal frame no longer matches X11 parent"
                    );
                    break;
                }
                ensure!(depth < 31, "terminal frame ancestry too deep");
                owner = accessible.get_property("Parent").await?;
            }
            let state: Vec<u32> = proxy(&self.bus, &self.terminal, ACCESSIBLE)
                .await?
                .call("GetState", &())
                .await?;
            if !state.first().is_some_and(|bits| bits & (1 << 25) != 0) {
                return Ok(Measured {
                    origin: (0, 0),
                    cell: (0, 0),
                    grid: (cols, rows),
                    visible: false,
                });
            }
            let (x, y, w, h) = extents(&self.bus, &self.terminal).await?;
            let (_, _, cw, ch): (i32, i32, i32, i32) = proxy(&self.bus, &self.terminal, TEXT)
                .await?
                .call("GetCharacterExtents", &(0i32, 0u32))
                .await?;
            if !(1..=128).contains(&cw) || !(1..=256).contains(&ch) || cols == 0 || rows == 0 {
                bail!("invalid terminal cell size");
            }
            let (dx, dy) = (w - i32::from(cols) * cw, h - i32::from(rows) * ch);
            ensure!(
                (0..=16).contains(&dx) && (0..=16).contains(&dy) && dx % 2 == 0 && dy % 2 == 0,
                "ambiguous terminal padding"
            );
            ensure!(
                x >= parent.0
                    && y >= parent.1
                    && x + w <= parent.0 + parent.2
                    && y + h <= parent.1 + parent.3,
                "terminal bounds outside parent"
            );
            Ok(Measured {
                origin: (x - parent.0 + dx / 2, y - parent.1 + dy / 2),
                cell: (cw as u16, ch as u16),
                grid: (cols, rows),
                visible: true,
            })
        })
    }
}
