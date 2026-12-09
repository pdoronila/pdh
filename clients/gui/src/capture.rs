//! Previews' layer 3 in the GUI (ADR 0042): a `ui.capture` notice opens a
//! small borderless window that draws the requested view tree, waits for
//! it to be drawn, takes the window's image from the window server and
//! answers `ui.capture.done` with it as a PNG. macOS lets an app capture
//! its own windows without the Screen Recording permission.

use std::time::Duration;

use gpui::{
    AnyWindowHandle, AppContext as _, Bounds, Context, IntoElement, ParentElement as _, Render,
    Styled as _, WeakEntity, Window, WindowBounds, WindowKind, WindowOptions, div, point, px, size,
};
use pdh_client::pdh_protocol::view::Node;
use serde_json::{Value, json};

use crate::bridge::Cmd;
use crate::theme;
use crate::window::Root;

/// How long a capture window gets to draw before it is captured.
const SETTLE: Duration = Duration::from_millis(400);

/// One `ui.capture` request: draw `tree` (the `plugin`/`view` view after
/// the preview's steps) `width` × `height` points.
#[derive(Debug, Clone)]
pub struct Job {
    pub request_id: String,
    pub plugin: String,
    pub view: String,
    pub tree: Node,
    pub width: f32,
    pub height: f32,
    pub steps: usize,
}

impl Job {
    /// Reads a request (`{plugin, view, tree, width?, height?, steps?}`).
    pub fn parse(request_id: String, request: &Value) -> Result<Self, String> {
        if !request["tree"].is_object() {
            return Err("not a view tree: no `tree` object".into());
        }
        let tree = serde_json::from_value(request["tree"].clone())
            .map_err(|e| format!("not a view tree: {e}"))?;
        let dim = |k: &str, default: f64, lo: f64, hi: f64| {
            #[allow(clippy::cast_possible_truncation)]
            let v = request[k].as_f64().unwrap_or(default).clamp(lo, hi) as f32;
            v
        };
        Ok(Self {
            request_id,
            plugin: request["plugin"].as_str().unwrap_or("").to_owned(),
            view: request["view"].as_str().unwrap_or("").to_owned(),
            tree,
            width: dim("width", 800., 240., 2400.),
            height: dim("height", 900., 160., 2400.),
            steps: request["steps"].as_array().map_or(0, Vec::len),
        })
    }

    /// The capture window's title: how it is found again.
    fn title(&self) -> String {
        format!("PDH capture {}", self.request_id)
    }
}

/// The capture window's root: draws the job's tree with the main window's
/// renderer.
pub struct CaptureView {
    root: WeakEntity<Root>,
    job: Job,
}

impl Render for CaptureView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let job = &self.job;
        let body = self
            .root
            .update(cx, |root, cx| {
                root.capture_body(&job.plugin, &job.view, &job.tree, cx)
            })
            .ok();
        div()
            .size_full()
            .bg(theme::bg())
            .text_color(theme::fg())
            .p_4()
            .children(body)
    }
}

impl Root {
    /// Takes a `ui.capture` request: queued, then drawn and captured one
    /// at a time.
    pub(crate) fn capture_requested(
        &mut self,
        request_id: String,
        request: &Value,
        cx: &mut Context<Self>,
    ) {
        match Job::parse(request_id.clone(), request) {
            Ok(job) => {
                self.captures.push_back(job);
                self.next_capture(cx);
            }
            Err(e) => self.send(Cmd::UiCaptureDone {
                request_id,
                result: Err(e),
            }),
        }
    }

    fn next_capture(&mut self, cx: &mut Context<Self>) {
        if self.capturing {
            return;
        }
        let Some(job) = self.captures.pop_front() else {
            return;
        };
        self.capturing = true;
        cx.spawn(async move |this, cx| {
            let request_id = job.request_id.clone();
            let steps = job.steps;
            let result = capture(this.clone(), job, cx).await.map(|png| {
                json!({ "png": png.base64, "width": png.width, "height": png.height,
                        "steps": steps })
            });
            let _ = this.update(cx, |root, cx| {
                root.send(Cmd::UiCaptureDone { request_id, result });
                root.capturing = false;
                root.next_capture(cx);
            });
        })
        .detach();
    }
}

/// Opens the job's window, lets it draw, captures and closes it.
async fn capture(root: WeakEntity<Root>, job: Job, cx: &mut gpui::AsyncApp) -> Result<Png, String> {
    let title = job.title();
    let bounds = Bounds::new(point(px(24.), px(24.)), size(px(job.width), px(job.height)));
    let handle: AnyWindowHandle = cx
        .update(|cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: None,
                    focus: false,
                    show: true,
                    kind: WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    ..Default::default()
                },
                |window, cx| {
                    window.set_window_title(&title);
                    cx.new(|_| CaptureView { root, job })
                },
            )
            .map(Into::into)
        })
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("could not open a capture window: {e}"))?;
    let _ = cx.update(|_| prepare(&title));
    cx.background_executor().timer(SETTLE).await;
    let shot = handle
        .update(cx, |_, window, _| {
            window.refresh();
        })
        .map_err(|e| e.to_string());
    cx.background_executor()
        .timer(Duration::from_millis(50))
        .await;
    let png = shot.and_then(|()| {
        handle
            .update(cx, |_, _, _| window_png(&title))
            .map_err(|e| e.to_string())
            .and_then(|r| r)
    });
    let _ = handle.update(cx, |_, window, _| window.remove_window());
    png
}

/// A captured image: the PNG, base64-encoded, and its size in pixels.
pub struct Png {
    base64: String,
    width: u32,
    height: u32,
}

/// Encodes RGBA pixels (`width × height × 4` bytes) as base64 PNG.
fn encode(rgba: &[u8], width: u32, height: u32) -> Result<Png, String> {
    use base64::Engine as _;
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(Png {
        base64: base64::engine::general_purpose::STANDARD.encode(out),
        width,
        height,
    })
}

/// Turns one row of 32-bit pixels laid out per `info` (a CGBitmapInfo)
/// into RGBA.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn to_rgba(row: &[u8], info: u32, out: &mut Vec<u8>) {
    let alpha = info & 0x1f;
    let little = info & 0x7000 == 0x2000;
    // Alpha first (premultiplied, plain or skipped): 2, 4, 6; last: 1, 3, 5.
    let first = matches!(alpha, 2 | 4 | 6);
    let skip = matches!(alpha, 0 | 5 | 6);
    for &[a, b, c, d] in row.as_chunks::<4>().0 {
        let (r, g, bl, al) = match (first, little) {
            (true, true) => (c, b, a, d),   // B G R A in memory
            (true, false) => (b, c, d, a),  // A R G B
            (false, true) => (d, c, b, a),  // A B G R
            (false, false) => (a, b, c, d), // R G B A
        };
        out.extend_from_slice(&[r, g, bl, if skip { 255 } else { al }]);
    }
}

/// Under test, or off macOS: a fixed 2 × 2 image.
#[cfg(any(test, not(target_os = "macos")))]
fn window_png(_title: &str) -> Result<Png, String> {
    encode(&[255, 0, 0, 255].repeat(4), 2, 2)
}

#[cfg(any(test, not(target_os = "macos")))]
fn prepare(_title: &str) {}

/// This process's window titled `title`.
#[cfg(all(target_os = "macos", not(test)))]
fn find(title: &str) -> Result<objc2::rc::Retained<objc2_app_kit::NSWindow>, String> {
    let mtm = objc2::MainThreadMarker::new().ok_or("not on the main thread")?;
    objc2_app_kit::NSApplication::sharedApplication(mtm)
        .windows()
        .iter()
        .find(|w| w.title().to_string() == title)
        .ok_or_else(|| format!("no window titled {title:?}"))
}

/// Hides the window's title-bar buttons, so the image is the view alone.
#[cfg(all(target_os = "macos", not(test)))]
fn prepare(title: &str) {
    use objc2_app_kit::NSWindowButton;
    if let Ok(w) = find(title) {
        for b in [
            NSWindowButton::CloseButton,
            NSWindowButton::MiniaturizeButton,
            NSWindowButton::ZoomButton,
        ] {
            if let Some(b) = w.standardWindowButton(b) {
                b.setHidden(true);
            }
        }
    }
}
/// The image of this process's window titled `title`, as the window
/// server has it (macOS lets an app capture its own windows without the
/// Screen Recording permission). Call on the main thread.
#[cfg(all(target_os = "macos", not(test)))]
#[allow(deprecated)] // CGWindowListCreateImage: ScreenCaptureKit would need the permission
fn window_png(title: &str) -> Result<Png, String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::{
        CGDataProvider, CGImage, CGWindowImageOption, CGWindowListCreateImage, CGWindowListOption,
    };

    let mtm = MainThreadMarker::new().ok_or("not on the main thread")?;
    let window = find(title)?;
    let number = u32::try_from(window.windowNumber()).map_err(|e| e.to_string())?;
    // AppKit frames count up from the primary screen's bottom; the window
    // server's down from its top.
    let primary = NSScreen::screens(mtm)
        .firstObject()
        .ok_or("no screen")?
        .frame();
    let f = window.frame();
    let bounds = CGRect::new(
        CGPoint::new(f.origin.x, primary.size.height - f.origin.y - f.size.height),
        CGSize::new(f.size.width, f.size.height),
    );
    let image = CGWindowListCreateImage(
        bounds,
        CGWindowListOption::OptionIncludingWindow,
        number,
        CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::BestResolution,
    )
    .ok_or("macOS returned no image of the window")?;
    let image = Some(&*image);
    if CGImage::bits_per_pixel(image) != 32 || CGImage::bits_per_component(image) != 8 {
        return Err(format!(
            "unexpected pixel format: {} bits per pixel",
            CGImage::bits_per_pixel(image)
        ));
    }
    let info = CGImage::bitmap_info(image).0;
    let (w, h) = (CGImage::width(image), CGImage::height(image));
    let per_row = CGImage::bytes_per_row(image);
    let provider = CGImage::data_provider(image).ok_or("the image has no data")?;
    let data = CGDataProvider::data(Some(&provider))
        .ok_or("the image's data could not be copied")?
        .to_vec();
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let start = y * per_row;
        let row = data
            .get(start..start + w * 4)
            .ok_or("the image's data is shorter than its size")?;
        to_rgba(row, info, &mut rgba);
    }
    let (w, h) = (
        u32::try_from(w).map_err(|e| e.to_string())?,
        u32::try_from(h).map_err(|e| e.to_string())?,
    );
    encode(&rgba, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_come_out_rgba_whatever_the_layout() {
        let px = [1, 2, 3, 4];
        let mut out = Vec::new();
        // BGRA, premultiplied first, 32-bit little endian (Apple silicon).
        to_rgba(&px, 0x2000 | 2, &mut out);
        assert_eq!(out, [3, 2, 1, 4]);
        out.clear();
        to_rgba(&px, 2, &mut out); // ARGB
        assert_eq!(out, [2, 3, 4, 1]);
        out.clear();
        to_rgba(&px, 1, &mut out); // RGBA
        assert_eq!(out, [1, 2, 3, 4]);
        out.clear();
        to_rgba(&px, 0x2000 | 6, &mut out); // BGRX: alpha skipped
        assert_eq!(out, [3, 2, 1, 255]);
    }

    #[test]
    fn a_png_round_trips() {
        use base64::Engine as _;
        let png = encode(&[9, 8, 7, 255].repeat(6), 3, 2).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png.base64)
            .unwrap();
        assert_eq!(&bytes[1..4], b"PNG");
        let info = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        assert_eq!((info.info().width, info.info().height), (3, 2));
    }

    #[test]
    fn requests_parse_and_clamp() {
        let job = Job::parse(
            "cap-1".into(),
            &json!({ "plugin": "p", "view": "v", "tree": { "type": "text", "text": "hi" },
                     "width": 10, "steps": [{}, {}] }),
        )
        .unwrap();
        assert_eq!((job.width, job.height, job.steps), (240., 900., 2));
        assert!(Job::parse("cap-2".into(), &json!({ "tree": 3 })).is_err());
    }
}
