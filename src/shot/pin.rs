//! A pinned screenshot window: borderless, always-on-top, draggable, zoomable with the mouse wheel,
//! and closable via Escape, right-click, or the hover close button. Multiple pinned windows can stay
//! on screen at the same time.

use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, HWND_TOPMOST, HTCAPTION, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageW, SetWindowPos, WM_NCLBUTTONDOWN,
};

use crate::rect::Rect;
use crate::settings::Settings;

const MIN_SCALE: f32 = 0.25;
const MAX_SCALE: f32 = 4.0;
const MIN_SIDE_PX: i32 = 48;

/// Clamps and computes the new pixel size for a pinned window after a zoom step.
pub fn scaled_size(base_w: u32, base_h: u32, scale: f32) -> (i32, i32) {
    let s = scale.clamp(MIN_SCALE, MAX_SCALE);
    let w = ((base_w as f32) * s).round().max(MIN_SIDE_PX as f32) as i32;
    let h = ((base_h as f32) * s).round().max(MIN_SIDE_PX as f32) as i32;
    (w, h)
}

/// Positions a newly created pinned window at `rect` as an always-on-top borderless window.
pub fn place_pinned(hwnd: isize, rect: Rect) {
    if hwnd == 0 {
        return;
    }
    // SAFETY: our own window handle.
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            Some(HWND_TOPMOST),
            rect.left,
            rect.top,
            rect.width().max(MIN_SIDE_PX),
            rect.height().max(MIN_SIDE_PX),
            SWP_SHOWWINDOW | SWP_NOACTIVATE,
        );
    }
}

fn begin_native_drag(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    // SAFETY: standard Win32 caption-drag initiation on our own window.
    unsafe {
        let _ = ReleaseCapture();
        let _ = SendMessageW(HWND(hwnd as *mut _), WM_NCLBUTTONDOWN, Some(WPARAM(HTCAPTION as usize)), Some(LPARAM(0)));
    }
}

fn resize_pinned(hwnd: isize, width: i32, height: i32) {
    if hwnd == 0 {
        return;
    }
    // SAFETY: our own window handle.
    unsafe {
        let h = HWND(hwnd as *mut _);
        let mut r = RECT::default();
        if GetWindowRect(h, &mut r).is_ok() {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), r.left, r.top, width, height, SWP_NOMOVE | SWP_NOACTIVATE);
        } else {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, width, height, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

fn set_opacity(hwnd: isize, alpha: u8) {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, SetLayeredWindowAttributes, GWL_EXSTYLE, WS_EX_LAYERED, LWA_ALPHA};
    use windows::Win32::Foundation::COLORREF;
    if hwnd == 0 { return; }
    unsafe {
        let h = HWND(hwnd as *mut _);
        let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
        SetWindowLongPtrW(h, GWL_EXSTYLE, style | WS_EX_LAYERED.0 as isize);
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), alpha, LWA_ALPHA);
    }
}

pub struct PinView {
    image: Arc<RenderImage>,
    base_w: u32,
    base_h: u32,
    scale: f32,
    focus: FocusHandle,
    live: super::ocr_layer::LiveText,
    opacity: f32,
    ocr_status: String,
}

impl PinView {
    pub fn new(image: Arc<RenderImage>, base_w: u32, base_h: u32, cx: &mut Context<Self>) -> Self {
        cx.on_release(|_, cx| {
            super::pin_closed(cx);
        })
        .detach();
        PinView { image, base_w, base_h, scale: 1.0, focus: cx.focus_handle(), live: Default::default(), opacity: 1.0, ocr_status: "OCR…".into() }
    }

    pub fn set_ocr_result(&mut self, result: Result<crate::win::ocr::OcrOutput, String>, cx: &mut Context<Self>) {
        match result {
            Ok(output) => {
                self.live.words = output.words;
                self.ocr_status = format!("OCR: {} words", self.live.words.len());
            }
            Err(e) => { self.ocr_status = format!("OCR: {e}"); }
        }
        cx.notify();
    }

    fn local(&self, p: Point<Pixels>, window: &Window) -> (f32, f32) {
        let size = window.viewport_size();
        (f32::from(p.x) * self.base_w as f32 / f32::from(size.width).max(1.),
         f32::from(p.y) * self.base_h as f32 / f32::from(size.height).max(1.))
    }

    fn close(window: &mut Window, cx: &mut Context<Self>) {
        let _ = cx;
        window.remove_window();
    }

    fn zoom(&mut self, ev: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let dy = match ev.delta {
            ScrollDelta::Lines(p) => p.y,
            ScrollDelta::Pixels(p) => f32::from(p.y) / 40.0,
        };
        if dy == 0.0 {
            return;
        }
        if ev.modifiers.shift {
            self.opacity = (self.opacity + if dy > 0.0 { 0.05 } else { -0.05 }).clamp(0.15, 1.0);
            let hwnd = super::hwnd_of(window);
            let alpha = (self.opacity * 255.).round() as u8;
            cx.spawn(async move |_, _| set_opacity(hwnd, alpha)).detach();
            cx.notify();
            return;
        }
        let factor = if dy > 0.0 { 1.1 } else { 1.0 / 1.1 };
        let next = (self.scale * factor).clamp(MIN_SCALE, MAX_SCALE);
        if (next - self.scale).abs() < 0.001 {
            return;
        }
        self.scale = next;
        let (w, h) = scaled_size(self.base_w, self.base_h, self.scale);
        // resized from a task: inside this handler the app is held, and the window's new size would never reach the toolkit
        let hwnd = super::hwnd_of(window);
        cx.spawn(async move |_, _| resize_pinned(hwnd, w, h)).detach();
        cx.notify();
    }
}

impl Render for PinView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let image = self.image.clone();
        // the line tells the picture from a background of its own colour; the settings can leave it out (issue 21)
        let line = !cx.try_global::<Settings>().is_some_and(|s| s.pin_borderless);
        let size = window.viewport_size();
        let sx = f32::from(size.width) / self.base_w as f32;
        let sy = f32::from(size.height) / self.base_h as f32;
        let highlights = self.live.selected_words().iter().map(|w| div().absolute().left(px(w.x * sx)).top(px(w.y * sy)).w(px(w.width * sx)).h(px(w.height * sy)).bg(hsla(0.60, 0.90, 0.55, 0.35))).collect::<Vec<_>>();
        div()
            .id("pin-window")
            .group("pin")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .when(line, |d| d.border_1().border_color(hsla(0.0, 0.0, 1.0, 0.35)))
            .cursor_grab()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    crate::snip::place::take_front(super::hwnd_of(window));
                    this.focus.focus(window, cx);
                    let p = this.local(ev.position, window);
                    if ev.modifiers.alt || !this.live.pointer(super::Ptr::Down, p) {
                        this.live.clear_selection();
                        begin_native_drag(super::hwnd_of(window));
                    }
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|_, _, window, cx| Self::close(window, cx)),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if this.live.dragging() {
                    let p = this.local(ev.position, window);
                    this.live.pointer(super::Ptr::Move, p);
                    cx.notify();
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                let p = this.local(ev.position, window);
                if this.live.pointer(super::Ptr::Up, p) { cx.notify(); }
            }))
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| this.zoom(ev, window, cx)))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" {
                    if this.live.clear_selection() { cx.notify(); } else { Self::close(window, cx); }
                } else if ev.keystroke.modifiers.control && ev.keystroke.key == "a" {
                    this.live.select_all();
                    cx.notify();
                } else if ev.keystroke.modifiers.control && ev.keystroke.key == "c"
                    && let Some(value) = this.live.selected_text() {
                    cx.background_executor().spawn(async move {
                        if let Err(e) = crate::snip::clip::write_text(&value) { log::warn!("pinned OCR copy: {e}"); }
                    }).detach();
                }
            }))
            // filled: the window's shape is a pixel off the picture's, and the strip left beside it showed as a white line (issue 21)
            .child(img(image).size_full().object_fit(ObjectFit::Fill))
            .children(highlights)
            .child(div().absolute().left(px(4.)).bottom(px(4.)).px(px(5.)).rounded(px(3.)).bg(hsla(0., 0., 0.1, 0.8)).text_color(gpui::white()).text_size(px(11.)).opacity(0.).group_hover("pin", |s| s.opacity(1.)).child(self.ocr_status.clone()))
            .child(
                div()
                    .id("pin-close")
                    .absolute()
                    .top(px(6.))
                    .right(px(6.))
                    .size(px(24.))
                    .rounded_full()
                    .bg(hsla(0.0, 0.0, 0.08, 0.72))
                    .hover(|s| s.bg(hsla(0.0, 0.75, 0.45, 0.92)))
                    .text_color(gpui::white())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .opacity(0.0)
                    .group_hover("pin", |s| s.opacity(1.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|_, _, window, cx| Self::close(window, cx)))
                    .child(Icon::new(IconName::X).size(px(13.))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::scaled_size;

    #[test]
    fn scaled_size_clamps_bounds_and_keeps_ratio() {
        assert_eq!(scaled_size(400, 200, 1.0), (400, 200));
        assert_eq!(scaled_size(400, 200, 2.0), (800, 400));
        assert_eq!(scaled_size(400, 200, 10.0), (1600, 800));
        assert_eq!(scaled_size(400, 200, 0.01), (100, 50));
        assert_eq!(scaled_size(100, 100, 0.25), (48, 48));
    }
}
