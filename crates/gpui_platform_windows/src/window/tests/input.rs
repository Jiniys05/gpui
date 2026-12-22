use super::{
    super::WindowsDragDropHandler, drop_files_global, inspect_window_on, with_custom_title_bar,
};
use crate::{WindowsPlatform, window::WindowsWindowInner};
use futures::{FutureExt, StreamExt, channel::mpsc};
use gpui::{
    App, Bounds, DispatchEventResult, FileDragPaths, FileDropEvent, InputHandler, MouseButton,
    Pixels, PlatformInput, PlatformInputHandler, Point, ScrollDelta, ScrollSource, UTF16Selection,
    Window, WindowBounds, point, px,
};
use std::{cell::RefCell, mem::ManuallyDrop, ops::Range, path::PathBuf, rc::Rc};
use windows::{
    Win32::{
        Foundation::{HGLOBAL, LPARAM, POINT, POINTL, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::{
            Com::{
                DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
            },
            Memory::{GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc},
            Ole::{
                CF_HDROP, CF_UNICODETEXT, CLIPBOARD_FORMAT, DROPEFFECT, DROPEFFECT_COPY,
                DROPEFFECT_NONE, IDropTarget,
            },
            SystemServices::{MK_CONTROL, MK_LBUTTON, MK_RBUTTON, MK_SHIFT, MK_XBUTTON1},
        },
        UI::{
            Input::KeyboardAndMouse::{GetCapture, VK_F8},
            Shell::SHCreateDataObject,
            WindowsAndMessaging::*,
        },
    },
    core::Owned,
};

#[test]
fn function_key_messages_reach_the_window_in_order() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let (down, up) = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |_, hwnd, _| {
            let (send, mut received) = mpsc::unbounded();
            let inner = platform.window_for_test(hwnd).unwrap();
            inner.state.callbacks.input.set(Some(Box::new(move |event| {
                if matches!(event, PlatformInput::KeyDown(_) | PlatformInput::KeyUp(_)) {
                    let _ = send.unbounded_send(event);
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            })));
            // Key down goes through the message loop's accelerator translation.
            let key = WPARAM(VK_F8.0.into());
            let down = 1 | (0x42 << 16);
            // SAFETY: Both messages target a live test HWND and carry only values.
            unsafe {
                PostMessageW(Some(hwnd), WM_KEYDOWN, key, LPARAM(down)).unwrap();
                PostMessageW(Some(hwnd), WM_KEYUP, key, LPARAM(down | (3 << 30))).unwrap();
            }
            (received.next().await, received.next().await)
        },
    )?;
    assert!(
        matches!(down, Some(PlatformInput::KeyDown(event)) if event.keystroke.key == "f8" && !event.is_held)
    );
    assert!(matches!(up, Some(PlatformInput::KeyUp(event)) if event.keystroke.key == "f8"));
    Ok(())
}

#[test]
fn capture_lasts_until_the_last_button_is_released() -> anyhow::Result<()> {
    let back = (XBUTTON1 as usize) << 16;
    let (left, right, x1) = (
        MK_LBUTTON.0 as usize,
        MK_RBUTTON.0 as usize,
        MK_XBUTTON1.0 as usize,
    );
    // Each step is a message, its `wParam`, and whether the window owns the capture afterwards.
    // The flags in `wParam` name the buttons that are down after the message.
    let sequences = [
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_RBUTTONDOWN, left | right, true),
            (WM_RBUTTONUP, left, true),
            (WM_LBUTTONUP, 0, false),
        ],
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_RBUTTONDOWN, left | right, true),
            (WM_LBUTTONUP, right, true),
            (WM_RBUTTONUP, 0, false),
        ],
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_XBUTTONDOWN, back | left | x1, true),
            (WM_XBUTTONUP, back | left, true),
            (WM_LBUTTONUP, 0, false),
        ],
        // Shift and control are reported in the same flags, but they aren't buttons.
        vec![
            (WM_LBUTTONDOWN, left, true),
            (WM_LBUTTONUP, (MK_SHIFT | MK_CONTROL).0 as usize, false),
        ],
    ];
    for steps in sequences {
        let (expected, captured): (Vec<_>, Vec<_>) =
            with_custom_title_bar(move |_, hwnd, _, _| {
                steps
                    .into_iter()
                    .map(|(message, flags, expected)| {
                        let position = LPARAM(64 | (80 << 16));
                        // SAFETY: The HWND belongs to this UI thread. The messages contain only
                        // packed integer coordinates and button flags.
                        let captured = unsafe {
                            SendMessageW(hwnd, message, Some(WPARAM(flags)), Some(position));
                            GetCapture() == hwnd
                        };
                        ((message, expected), (message, captured))
                    })
                    .unzip()
            })?;
        assert_eq!(captured, expected);
    }
    Ok(())
}

#[test]
fn client_drag_captures_until_release_and_wheels_use_screen_coordinates() -> anyhow::Result<()> {
    let (captured, released, events, scale) =
        with_custom_title_bar(|window, hwnd, _, platform| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let settings = &inner.system_settings().mouse_wheel_settings;
            settings.wheel_scroll_lines.set(3);
            settings.wheel_scroll_chars.set(3);
            let events = Rc::new(RefCell::new(Vec::new()));
            inner.state.callbacks.input.set(Some(Box::new({
                let events = events.clone();
                move |event| {
                    events.borrow_mut().push(event);
                    DispatchEventResult {
                        propagate: false,
                        default_prevented: false,
                    }
                }
            })));
            let coords = |x: i32, y: i32| LPARAM(((x & 0xffff) | (y << 16)) as isize);
            let mut screen = POINT { x: 64, y: 80 };
            // SAFETY: The HWND belongs to this UI thread. The messages contain only
            // packed integer coordinates, button flags and signed wheel deltas.
            unsafe {
                SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(1)), Some(coords(64, 80)));
                SendMessageW(hwnd, WM_MOUSEMOVE, Some(WPARAM(1)), Some(coords(160, 120)));
                let captured = GetCapture() == hwnd;
                SendMessageW(hwnd, WM_LBUTTONUP, None, Some(coords(160, 120)));
                let released = GetCapture().is_invalid();
                ClientToScreen(hwnd, &mut screen).ok().unwrap();
                for message in [WM_MOUSEWHEEL, WM_MOUSEHWHEEL] {
                    for delta in [120i16, -120] {
                        SendMessageW(
                            hwnd,
                            message,
                            Some(WPARAM((delta as u16 as usize) << 16)),
                            Some(coords(screen.x, screen.y)),
                        );
                    }
                }
                (captured, released, events, window.scale_factor())
            }
        })?;
    assert!(captured && released);
    let mut events = events.take().into_iter();
    let start = point(px(64. / scale), px(80. / scale));
    let end = point(px(160. / scale), px(120. / scale));
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseDown(e)) if e.button == MouseButton::Left && e.position == start)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseMove(e)) if e.pressed_button == Some(MouseButton::Left) && e.position == end)
    );
    assert!(
        matches!(events.next(), Some(PlatformInput::MouseUp(e)) if e.button == MouseButton::Left && e.position == end)
    );
    for (horizontal, sign) in [(false, 1.), (false, -1.), (true, -1.), (true, 1.)] {
        let Some(PlatformInput::Scroll(event)) = events.next() else {
            panic!("missing wheel event")
        };
        assert_eq!(event.position, start);
        assert_eq!(event.source, ScrollSource::Pointer);
        let ScrollDelta::Lines(delta) = event.delta else {
            panic!("expected discrete wheel")
        };
        let (axis, other) = if horizontal || event.modifiers.shift {
            (delta.x, delta.y)
        } else {
            (delta.y, delta.x)
        };
        assert_eq!(other, 0.);
        assert_eq!(axis.signum(), sign);
    }
    Ok(())
}

#[test]
fn page_scroll_uses_the_logical_window_height() -> anyhow::Result<()> {
    let (events, height) = with_custom_title_bar(|window, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let lines = &inner
            .system_settings()
            .mouse_wheel_settings
            .wheel_scroll_lines;
        let events = Rc::new(RefCell::new(Vec::new()));
        inner.state.callbacks.input.set(Some(Box::new({
            let events = events.clone();
            move |event| {
                if let PlatformInput::Scroll(event) = event {
                    events.borrow_mut().push(event.delta);
                }
                DispatchEventResult {
                    propagate: false,
                    default_prevented: false,
                }
            }
        })));
        for (setting, delta) in [(u32::MAX, 120i16), (u32::MAX, -60), (3, 60), (0, 120)] {
            lines.set(setting);
            let wheel = WPARAM((delta as u16 as usize) << 16);
            // SAFETY: Only the hidden test window receives the packed wheel delta.
            unsafe { SendMessageW(hwnd, WM_MOUSEWHEEL, Some(wheel), Some(LPARAM(0))) };
        }
        (events.take(), window.viewport_size().height)
    })?;
    assert!(height > px(0.));
    let [
        ScrollDelta::Pixels(up),
        ScrollDelta::Pixels(down),
        ScrollDelta::Lines(lines),
        ScrollDelta::Lines(disabled),
    ] = events.as_slice()
    else {
        panic!("unexpected wheel events: {events:?}")
    };
    assert_eq!(*up, point(px(0.), height));
    assert_eq!(*down, point(px(0.), height * -0.5));
    assert_eq!(*lines, point(0., 1.5));
    assert_eq!(*disabled, point(0., 0.));
    Ok(())
}

#[test]
fn ime_character_commits_to_the_window_input_handler() -> anyhow::Result<()> {
    let platform = Rc::new(WindowsPlatform::for_window_tests()?);
    let text = inspect_window_on(
        platform.clone(),
        WindowBounds::Windowed,
        None,
        async move |cx, hwnd, _| {
            let inner = platform.window_for_test(hwnd).unwrap();
            let (send, mut commits) = mpsc::unbounded();
            inner
                .state
                .input_handler
                .set(Some(PlatformInputHandler::new(
                    cx.clone(),
                    Box::new(Commit(send)),
                )));
            // SAFETY: DefWindowProcW turns this UTF-16 unit into WM_CHAR on the live Unicode HWND.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_IME_CHAR,
                    Some(WPARAM('é' as usize)),
                    Some(LPARAM(1)),
                );
            }
            // DefWindowProcW can post WM_CHAR rather than dispatching it inline.
            let timeout = cx
                .background_executor()
                .timer(std::time::Duration::from_secs(10));
            futures::select! {
                text = commits.next().fuse() => text,
                _ = timeout.fuse() => None,
            }
        },
    )?;
    assert_eq!(text.as_deref(), Some("é"));
    Ok(())
}

struct Commit(mpsc::UnboundedSender<String>);

impl InputHandler for Commit {
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        _: &mut App,
    ) {
        let _ = self.0.unbounded_send(text.into());
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }
    fn marked_text_range(&mut self, _: &mut Window, _: &mut App) -> Option<Range<usize>> {
        None
    }
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) {
    }
    fn unmark_text(&mut self, _: &mut Window, _: &mut App) {}
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Bounds<Pixels>> {
        None
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }
}

/// Drags `global` over the window, then drops it there or leaves, depending on `drop`.
/// Returns the effect that each step answered and the input events that the window got.
fn drag_over_window(
    inner: &Rc<WindowsWindowInner>,
    format: CLIPBOARD_FORMAT,
    global: Owned<HGLOBAL>,
    drop: bool,
) -> windows::core::Result<(Vec<DROPEFFECT>, Vec<PlatformInput>)> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let previous = inner.state.callbacks.input.replace(Some(Box::new({
        let events = events.clone();
        move |event| {
            events.borrow_mut().push(event);
            DispatchEventResult {
                propagate: false,
                default_prevented: false,
            }
        }
    })));
    let target: IDropTarget = WindowsDragDropHandler::new(inner.clone()).into();
    let position = POINTL { x: 64, y: 80 };
    let mut effects = Vec::new();
    // SAFETY: `format` and `medium` describe `global`, a valid moveable global. A successful
    // `SetData` takes ownership of it. The effect outlives each synchronous call.
    unsafe {
        let data: IDataObject = SHCreateDataObject(None, None, None::<&IDataObject>)?;
        let format = FORMATETC {
            cfFormat: format.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as _,
        };
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as _,
            u: STGMEDIUM_0 { hGlobal: *global },
            pUnkForRelease: ManuallyDrop::new(None),
        };
        data.SetData(&format, &medium, true)?;
        std::mem::forget(global);

        let mut effect = DROPEFFECT_COPY;
        target.DragEnter(&data, MK_LBUTTON, position, &mut effect)?;
        effects.push(effect);
        effect = DROPEFFECT_COPY;
        target.DragOver(MK_LBUTTON, position, &mut effect)?;
        effects.push(effect);
        if drop {
            effect = DROPEFFECT_COPY;
            target.Drop(&data, MK_LBUTTON, position, &mut effect)?;
            effects.push(effect);
        } else {
            target.DragLeave()?;
        }
    }
    inner.state.callbacks.input.set(previous);
    Ok((effects, events.take()))
}

#[test]
fn drags_without_files_are_refused() -> anyhow::Result<()> {
    let (dropped, left) = with_custom_title_bar(|_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let drag_text = |drop| {
            // SAFETY: The zeroed allocation holds an empty null-terminated UTF-16 string.
            let text = unsafe { Owned::new(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, 2)?) };
            drag_over_window(&inner, CF_UNICODETEXT, text, drop)
        };
        (drag_text(true), drag_text(false))
    })?;
    let (effects, events) = dropped?;
    assert_eq!(effects, [DROPEFFECT_NONE; 3]);
    assert!(events.is_empty(), "{events:?}");
    let (effects, events) = left?;
    assert_eq!(effects, [DROPEFFECT_NONE; 2]);
    assert!(events.is_empty(), "{events:?}");
    Ok(())
}

#[test]
fn drags_with_files_are_accepted() -> anyhow::Result<()> {
    let path = PathBuf::from(r"C:\Temp\file.txt");
    let dragged = path.clone();
    let (dropped, left) = with_custom_title_bar(move |_, hwnd, _, platform| {
        let inner = platform.window_for_test(hwnd).unwrap();
        let drag_file = |drop| {
            let files = drop_files_global(&FileDragPaths::new([(dragged.clone(), false)])).unwrap();
            drag_over_window(&inner, CF_HDROP, files, drop)
        };
        (drag_file(true), drag_file(false))
    })?;
    let (effects, events) = dropped?;
    assert_eq!(effects, [DROPEFFECT_COPY; 3]);
    assert!(
        matches!(
            events.as_slice(),
            [
                PlatformInput::FileDrop(FileDropEvent::Entered { paths, .. }),
                PlatformInput::FileDrop(FileDropEvent::Pending { .. }),
                PlatformInput::FileDrop(FileDropEvent::Submit { .. }),
            ] if paths.paths() == [path]
        ),
        "{events:?}"
    );
    let (effects, events) = left?;
    assert_eq!(effects, [DROPEFFECT_COPY; 2]);
    assert!(
        matches!(
            events.as_slice(),
            [
                PlatformInput::FileDrop(FileDropEvent::Entered { .. }),
                PlatformInput::FileDrop(FileDropEvent::Pending { .. }),
                PlatformInput::FileDrop(FileDropEvent::Exited),
            ]
        ),
        "{events:?}"
    );
    Ok(())
}
