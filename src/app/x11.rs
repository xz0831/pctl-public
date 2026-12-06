//! CPU pictures in an owned X11 terminal, using the app's existing placements.
mod geometry;
use super::gfx::{self, Crop, Want};
use anyhow::{Context, Result, ensure};
use geometry::{Measured, Tracker};
use std::{
    collections::HashMap,
    io::{Cursor, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        Event,
        shape::{ConnectionExt as _, SK, SO},
        xproto::*,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

static LEAVING: AtomicBool = AtomicBool::new(false);
pub(super) fn leave() {
    LEAVING.store(true, Ordering::Relaxed);
}

struct Frame {
    serial: u64,
    want: Vec<Want>,
    png: HashMap<u32, Arc<[u8]>>,
}
pub(super) enum Update {
    Geometry(u64, Measured),
    Unavailable,
    Refused(u32, String),
    Failed(String),
}
pub(super) struct Backend {
    pending: Arc<Mutex<Option<Frame>>>,
    png: HashMap<u32, Arc<[u8]>>,
    want: Vec<Want>,
    updates: mpsc::Receiver<Update>,
    stop: Arc<AtomicBool>,
    pub ready: bool,
    serial: u64,
    initial: Option<Update>,
}
impl Backend {
    pub fn start() -> Option<Self> {
        if std::env::var_os("DISPLAY").is_none()
            || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s == "wayland")
        {
            return None;
        }
        let parent = std::env::var("WINDOWID").ok()?.parse().ok()?;
        let marker = format!("pctl{}", uuid::Uuid::new_v4().simple());
        if usize::from(crossterm::terminal::size().ok()?.0) < marker.len() {
            return None;
        }
        // Startup owns the empty alternate screen. The first app frame clears this concealed marker.
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .ok()?
            .write_all(format!("\x1b7\x1b[1;1H\x1b[8m{marker}\x1b[0m\x1b8").as_bytes())
            .ok()?;
        let pending = Arc::new(Mutex::new(None));
        let frames = pending.clone();
        let (events, updates) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        LEAVING.store(false, Ordering::Relaxed);
        std::thread::spawn(move || {
            if let Err(e) = run(parent, &marker, frames, &events, &stopped) {
                log(serde_json::json!({"error":format!("{e:#}")}));
                let _ = events.send(Update::Failed(format!("X11: {e:#}")));
            }
            stopped.store(true, Ordering::Relaxed);
        });
        let initial = match updates.recv_timeout(Duration::from_secs(2)) {
            Ok(update) => update,
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                log(serde_json::json!({"startup_failed":"terminal identification timed out"}));
                Update::Failed("X11 terminal identification timed out".into())
            }
        };
        Some(Self {
            pending,
            png: HashMap::new(),
            want: vec![],
            updates,
            stop,
            ready: false,
            serial: 0,
            initial: Some(initial),
        })
    }
    pub fn update(&mut self) -> Option<Update> {
        match self
            .initial
            .take()
            .map(Ok)
            .unwrap_or_else(|| self.updates.try_recv())
        {
            Ok(Update::Geometry(serial, m)) => {
                self.serial = serial;
                self.ready = true;
                Some(Update::Geometry(serial, m))
            }
            Ok(Update::Unavailable) => Some(Update::Unavailable),
            Ok(update) => Some(update),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Update::Failed("X11 renderer ended".into()))
            }
        }
    }
    pub fn upload(&mut self, id: u32, png: &[u8]) -> bool {
        self.png.insert(id, Arc::from(png));
        !self.stop.load(Ordering::Relaxed)
    }
    pub fn free(&mut self, id: u32) -> bool {
        self.png.remove(&id);
        self.want.retain(|(_, image, ..)| *image != id);
        self.publish()
    }
    pub fn sync(&mut self, want: &[Want]) -> bool {
        self.want = want.to_vec();
        self.publish()
    }
    pub fn forget(&mut self) -> bool {
        self.png.clear();
        self.want.clear();
        self.publish()
    }
    fn publish(&self) -> bool {
        // One desired frame replaces its predecessor, including its complete image ownership.
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(Frame {
            serial: self.serial,
            want: self.want.clone(),
            png: self.png.clone(),
        });
        !self.stop.load(Ordering::Relaxed)
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
fn log(value: serde_json::Value) {
    gfx::log(format!("\nX11 {value}\n").as_bytes());
}

struct Image {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}
impl Image {
    fn decode(data: &[u8]) -> Result<Self> {
        let (w, h) = gfx::png_size(data).context("invalid PNG")?;
        let mut decoder = png::Decoder::new(Cursor::new(data));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info()?;
        let mut pixels = vec![0; reader.output_buffer_size().context("PNG buffer overflow")?];
        let info = reader.next_frame(&mut pixels)?;
        ensure!((info.width, info.height) == (w, h), "PNG size changed");
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for p in pixels[..info.buffer_size()].chunks_exact(info.color_type.samples()) {
            let pixel = match info.color_type {
                png::ColorType::Rgb => [p[0], p[1], p[2], 255],
                png::ColorType::Rgba => [p[0], p[1], p[2], p[3]],
                png::ColorType::Grayscale => [p[0], p[0], p[0], 255],
                png::ColorType::GrayscaleAlpha => [p[0], p[0], p[0], p[1]],
                _ => anyhow::bail!("unexpanded PNG"),
            };
            ensure!(pixel[3] == 255, "transparent PNG is not drawn here");
            rgba.extend_from_slice(&pixel);
        }
        Ok(Self { w, h, rgba })
    }
    fn crop(&self, crop: Option<Crop>, w: u16, h: u16) -> Result<Vec<u8>> {
        ensure!(
            w > 0 && h > 0 && u64::from(w) * u64::from(h) <= gfx::MAX_PIXELS,
            "invalid placement size"
        );
        let c = crop.unwrap_or(Crop {
            x: 0,
            y: 0,
            w: self.w,
            h: self.h,
        });
        ensure!(
            c.w > 0
                && c.h > 0
                && c.x.checked_add(c.w).is_some_and(|x| x <= self.w)
                && c.y.checked_add(c.h).is_some_and(|y| y <= self.h),
            "crop outside PNG"
        );
        let mut out = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        // shortcut: CPU nearest-neighbour scaling; replace if real-size review finds unreadable detail.
        for y in 0..u32::from(h) {
            for x in 0..u32::from(w) {
                let at = (((c.y + y * c.h / u32::from(h)) * self.w + c.x + x * c.w / u32::from(w))
                    as usize)
                    * 4;
                let p = &self.rgba[at..at + 4];
                out.extend_from_slice(&[p[2], p[1], p[0], 0]);
            }
        }
        Ok(out)
    }
}
struct Placed {
    window: u32,
    pixmap: u32,
    want: Want,
    serial: u64,
}
struct Renderer {
    conn: RustConnection,
    parent: u32,
    visual: u32,
    gc: u32,
    images: HashMap<u32, std::result::Result<Image, String>>,
    placed: HashMap<u32, Placed>,
}
impl Renderer {
    fn new(parent: u32) -> Result<Self> {
        let (conn, screen) = x11rb::connect(None)?;
        let root = &conn.setup().roots[screen];
        let g = conn.get_geometry(parent)?.reply()?;
        let a = conn.get_window_attributes(parent)?.reply()?;
        ensure!(
            g.depth == 24 && a.visual == root.root_visual,
            "unsupported X11 visual"
        );
        ensure!(
            conn.setup().image_byte_order == ImageOrder::LSB_FIRST
                && conn
                    .setup()
                    .pixmap_formats
                    .iter()
                    .any(|f| f.depth == 24 && f.bits_per_pixel == 32),
            "unsupported X11 pixel storage"
        );
        let v = root
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == a.visual)
            .context("no X11 visual")?;
        ensure!(
            (v.red_mask, v.green_mask, v.blue_mask) == (0xff0000, 0xff00, 0xff),
            "unsupported X11 colour masks"
        );
        conn.shape_query_version()?.reply()?;
        conn.change_window_attributes(
            parent,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )?
        .check()?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, parent, &CreateGCAux::new())?.check()?;
        Ok(Self {
            conn,
            parent,
            visual: a.visual,
            gc,
            images: HashMap::new(),
            placed: HashMap::new(),
        })
    }
    fn clear(&mut self) -> Result<()> {
        for (_, p) in self.placed.drain() {
            self.conn.destroy_window(p.window)?.check()?;
            self.conn.free_pixmap(p.pixmap)?.check()?;
        }
        self.conn.flush()?;
        Ok(())
    }
    fn sync(&mut self, want: &[Want], serial: u64, m: Measured) -> Result<()> {
        let gone: Vec<_> = self
            .placed
            .keys()
            .copied()
            .filter(|cell| !want.iter().any(|w| w.0 == *cell))
            .collect();
        for cell in gone {
            let p = self.placed.remove(&cell).unwrap();
            self.conn.destroy_window(p.window)?.check()?;
            self.conn.free_pixmap(p.pixmap)?.check()?;
            log(serde_json::json!({"removed":cell}));
        }
        for &(cell, img, r, crop) in want {
            let key = (cell, img, r, crop);
            if self
                .placed
                .get(&cell)
                .is_some_and(|p| p.want == key && p.serial == serial)
            {
                continue;
            }
            let (w, h) = (
                r.width
                    .checked_mul(m.cell.0)
                    .context("placement width overflow")?,
                r.height
                    .checked_mul(m.cell.1)
                    .context("placement height overflow")?,
            );
            let (x, y) = (
                m.origin.0 + i32::from(r.x) * i32::from(m.cell.0),
                m.origin.1 + i32::from(r.y) * i32::from(m.cell.1),
            );
            let (x, y) = (i16::try_from(x)?, i16::try_from(y)?);
            let image = match self.images.get(&img).context("picture was not uploaded")? {
                Ok(image) => image,
                Err(_) => continue,
            };
            let pixels = image.crop(crop, w, h)?;
            let window = if let Some(old) = self.placed.remove(&cell) {
                self.conn.free_pixmap(old.pixmap)?.check()?;
                old.window
            } else {
                let win = self.conn.generate_id()?;
                self.conn
                    .create_window(
                        24,
                        win,
                        self.parent,
                        x,
                        y,
                        w,
                        h,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        self.visual,
                        &CreateWindowAux::new(),
                    )?
                    .check()?;
                self.conn.change_property8(
                    PropMode::REPLACE,
                    win,
                    AtomEnum::WM_NAME,
                    AtomEnum::STRING,
                    b"pctl-raster",
                )?;
                self.conn
                    .shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[])?
                    .check()?;
                win
            };
            let pixmap = self.conn.generate_id()?;
            self.conn.create_pixmap(24, pixmap, window, w, h)?.check()?;
            let stride = usize::from(w) * 4;
            let rows = ((self.conn.maximum_request_bytes() - 128) / stride).max(1);
            for (i, chunk) in pixels.chunks(rows * stride).enumerate() {
                self.conn
                    .put_image(
                        ImageFormat::Z_PIXMAP,
                        pixmap,
                        self.gc,
                        w,
                        (chunk.len() / stride) as u16,
                        0,
                        i16::try_from(i * rows)?,
                        0,
                        24,
                        chunk,
                    )?
                    .check()?;
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(i32::from(x))
                        .y(i32::from(y))
                        .width(u32::from(w))
                        .height(u32::from(h)),
                )?
                .check()?;
            self.conn
                .change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().background_pixmap(pixmap),
                )?
                .check()?;
            self.conn.clear_area(false, window, 0, 0, w, h)?.check()?;
            self.conn.map_window(window)?.check()?;
            self.placed.insert(
                cell,
                Placed {
                    window,
                    pixmap,
                    want: key,
                    serial,
                },
            );
            log(
                serde_json::json!({"cell":cell,"image":img,"window":window,"rect":[x,y,w,h],"crop":crop.map(|c|[c.x,c.y,c.w,c.h]),"generation":serial}),
            );
        }
        self.conn.flush()?;
        Ok(())
    }
}
fn run(
    parent: u32,
    marker: &str,
    pending: Arc<Mutex<Option<Frame>>>,
    events: &mpsc::Sender<Update>,
    stop: &AtomicBool,
) -> Result<()> {
    let mut renderer = Renderer::new(parent)?;
    let tracker = Tracker::bind(&renderer.conn, parent, marker)?;
    let mut measured = None;
    let mut serial = 0;
    let mut next = Instant::now();
    let mut frame: Option<Frame> = None;
    let mut unavailable_since = None;
    while !stop.load(Ordering::Relaxed) && !LEAVING.load(Ordering::Relaxed) {
        while let Some(event) = renderer.conn.poll_for_event()? {
            if matches!(event,Event::DestroyNotify(e) if e.window==parent) {
                return Ok(());
            }
            if let Event::Error(e) = event {
                anyhow::bail!("X11: {e:?}");
            }
        }
        if Instant::now() >= next {
            next = Instant::now() + Duration::from_millis(100);
            let (cols, rows) = crossterm::terminal::size()?;
            match tracker.measure(&renderer.conn, parent, cols, rows) {
                Ok(m) if measured != Some(m) => {
                    unavailable_since = None;
                    renderer.clear()?;
                    measured = Some(m);
                    serial += 1;
                    frame = None;
                    log(serde_json::json!({"geometry":m,"generation":serial,"parent":parent}));
                    if events.send(Update::Geometry(serial, m)).is_err() {
                        return Ok(());
                    }
                }
                Ok(_) => {
                    unavailable_since = None;
                }
                // A resize can precede the tty's new rows/columns. Hide until they agree.
                Err(e) => {
                    renderer.clear()?;
                    frame = None;
                    if measured.take().is_some() {
                        let _ = events.send(Update::Unavailable);
                    }
                    log(serde_json::json!({"geometry_unavailable":e.to_string()}));
                    ensure!(
                        unavailable_since.get_or_insert_with(Instant::now).elapsed()
                            < Duration::from_secs(2),
                        "terminal geometry did not recover: {e}"
                    );
                }
            }
        }
        if let Some(next) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
            frame = Some(next);
        }
        if let (Some(m), Some(frame)) = (measured, frame.as_ref())
            && m.visible
            && frame.serial == serial
        {
            renderer.images.retain(|id, _| frame.png.contains_key(id));
            for (_, id, ..) in &frame.want {
                if !renderer.images.contains_key(id) {
                    let png = frame.png.get(id).context("picture was not uploaded")?;
                    let image = Image::decode(png).map_err(|e| e.to_string());
                    if let Err(why) = &image {
                        let _ = events.send(Update::Refused(*id, why.clone()));
                    }
                    renderer.images.insert(*id, image);
                }
            }
            renderer.sync(&frame.want, serial, m)?;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    renderer.clear()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_crop_and_destination_are_the_same_pixels_the_cell_requested() {
        let image = Image {
            w: 2,
            h: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        };
        let row = vec![
            255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0, 255, 255, 255, 0,
        ];
        assert_eq!(
            image
                .crop(
                    Some(Crop {
                        x: 0,
                        y: 1,
                        w: 2,
                        h: 1
                    }),
                    4,
                    2
                )
                .unwrap(),
            [row.clone(), row].concat()
        );
        assert!(
            image
                .crop(
                    Some(Crop {
                        x: 1,
                        y: 0,
                        w: 2,
                        h: 1
                    }),
                    2,
                    1
                )
                .is_err()
        );
        assert!(image.crop(None, 0, 1).is_err());
    }
    #[test]
    fn transparent_pixels_are_refused_instead_of_given_a_false_background() {
        let mut png = vec![];
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[255, 0, 0, 0])
                .unwrap();
        }
        assert!(
            Image::decode(&png)
                .err()
                .unwrap()
                .to_string()
                .contains("transparent")
        );
        png.clear();
        {
            let mut encoder = png::Encoder::new(&mut png, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[255, 0, 0, 255])
                .unwrap();
        }
        assert_eq!(Image::decode(&png).unwrap().rgba, [255, 0, 0, 255]);
    }
}
