use gpui_kit::{App, Window};

#[cfg(any(target_os = "macos", windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrayCommand {
    Show,
    OpenSettings,
    Quit,
}

#[cfg(any(target_os = "macos", windows))]
mod platform {
    use super::TrayCommand;
    use crate::settings::Settings;
    use gpui_kit::{App, Global, Window};
    use image::imageops::FilterType;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
        task::{Poll, Waker},
    };
    use tray_icon::{
        Icon, TrayIcon, TrayIconBuilder,
        menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem},
    };

    const APP_ICON_PNG: &[u8] = include_bytes!("../resources/app-icon.png");
    const SHOW_MENU_ID: &str = "tray-show";
    const SETTINGS_MENU_ID: &str = "tray-settings";
    const QUIT_MENU_ID: &str = "tray-quit";

    // macOS menu bar items sit at 18pt (36px @2x Retina); Windows uses 32px for high-DPI trays.
    #[cfg(target_os = "macos")]
    const ICON_PIXELS: u32 = 36;
    #[cfg(target_os = "macos")]
    const ICON_SCALE: f64 = 2.0;
    #[cfg(windows)]
    const ICON_PIXELS: u32 = 32;
    #[cfg(windows)]
    const ICON_SCALE: f64 = 1.0;

    struct TrayState {
        tray: Option<TrayIcon>,
        visible: bool,
        hidden_to_tray: bool,
        #[cfg(windows)]
        pending_initial_show: bool,
    }

    impl Global for TrayState {}

    #[cfg(target_os = "macos")]
    pub(super) struct MinimizeObserver {
        token: Option<
            objc2::rc::Retained<
                objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>,
            >,
        >,
    }

    #[cfg(target_os = "macos")]
    impl Drop for MinimizeObserver {
        fn drop(&mut self) {
            if let Some(token) = self.token.take() {
                // SAFETY: `token` is the opaque observer returned by `addObserverForName:object:queue:usingBlock:`.
                unsafe {
                    objc2_foundation::NSNotificationCenter::defaultCenter()
                        .removeObserver(token.as_ref());
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) struct MinimizeObserver;

    struct AsyncQueue<T> {
        state: Mutex<(VecDeque<T>, Option<Waker>)>,
    }

    impl<T> AsyncQueue<T> {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((VecDeque::new(), None)),
            })
        }

        fn push(&self, item: T) {
            let mut guard = self.state.lock().expect("tray queue lock poisoned");
            guard.0.push_back(item);
            if let Some(waker) = guard.1.take() {
                waker.wake();
            }
        }

        async fn next(&self) -> T {
            std::future::poll_fn(|cx| {
                let mut guard = self.state.lock().expect("tray queue lock poisoned");
                if let Some(item) = guard.0.pop_front() {
                    Poll::Ready(item)
                } else {
                    guard.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
            .await
        }
    }

    fn decode_tray_icon(size: u32) -> Result<(Vec<u8>, u32, u32), String> {
        let image = image::load_from_memory(APP_ICON_PNG)
            .map_err(|error| format!("decode app icon: {error}"))?;
        let rgba = image
            .resize_exact(size, size, FilterType::Lanczos3)
            .to_rgba8();
        Ok((rgba.into_raw(), size, size))
    }

    fn build_tray_icon() -> Result<TrayIcon, String> {
        let (rgba, width, height) = decode_tray_icon(ICON_PIXELS)?;
        let icon = Icon::from_rgba_with_scale(rgba, width, height, ICON_SCALE)
            .map_err(|error| format!("create tray icon image: {error}"))?;

        let menu = Menu::new();
        let show = MenuItem::with_id(SHOW_MENU_ID, "Show SSH Tunnel Plus", true, None);
        let settings = MenuItem::with_id(SETTINGS_MENU_ID, "Settings…", true, None);
        let separator = PredefinedMenuItem::separator();
        let quit = MenuItem::with_id(QUIT_MENU_ID, "Quit SSH Tunnel Plus", true, None);
        menu.append_items(&[&show, &settings, &separator, &quit])
            .map_err(|error| format!("build tray menu: {error}"))?;

        TrayIconBuilder::new()
            .with_tooltip("SSH Tunnel Plus")
            .with_icon(icon)
            .with_menu(Box::new(menu))
            // macOS opens the menu on left-click; Windows restores on left-click and opens the menu on right-click.
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .with_menu_on_right_click(true)
            .build()
            .map_err(|error| format!("create tray icon: {error}"))
    }

    fn command_for_menu_id(id: &MenuId) -> Option<TrayCommand> {
        match id.0.as_str() {
            SHOW_MENU_ID => Some(TrayCommand::Show),
            SETTINGS_MENU_ID => Some(TrayCommand::OpenSettings),
            QUIT_MENU_ID => Some(TrayCommand::Quit),
            _ => None,
        }
    }

    pub(super) fn init(
        on_command: impl Fn(TrayCommand, &mut App) + 'static,
        cx: &mut App,
    ) -> Result<(), String> {
        let queue = AsyncQueue::new();

        let menu_queue = queue.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some(command) = command_for_menu_id(event.id()) {
                menu_queue.push(command);
            }
        })));

        #[cfg(windows)]
        {
            use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
            let click_queue = queue.clone();
            TrayIconEvent::set_event_handler(Some(move |event| {
                if matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                ) {
                    click_queue.push(TrayCommand::Show);
                }
            }));
        }

        let enabled = cx.global::<Settings>().minimize_to_tray;
        let (tray, visible, init_result) = if enabled {
            match build_tray_icon() {
                Ok(tray) => (Some(tray), true, Ok(())),
                Err(error) => (None, false, Err(error)),
            }
        } else {
            (None, false, Ok(()))
        };

        cx.set_global(TrayState {
            tray,
            visible,
            hidden_to_tray: false,
            #[cfg(windows)]
            pending_initial_show: false,
        });

        cx.spawn(async move |cx| {
            loop {
                let command = queue.next().await;
                cx.update(|cx| on_command(command, cx));
            }
        })
        .detach();

        init_result
    }

    pub(super) fn observe_minimize(
        window: &mut Window,
        on_minimize: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut App,
    ) -> MinimizeObserver {
        #[cfg(target_os = "macos")]
        {
            use block2::RcBlock;
            use gpui_kit::AppContext;
            use objc2::runtime::AnyObject;
            use objc2_app_kit::NSWindowDidMiniaturizeNotification;
            use objc2_foundation::{NSNotification, NSNotificationCenter};
            use std::ptr::NonNull;

            let queue = AsyncQueue::<()>::new();
            let push_queue = queue.clone();
            // `windowDidChangeOcclusionState:` can fire before `isMiniaturized` flips to true,
            // so observe `NSWindowDidMiniaturizeNotification` directly on macOS.
            let token = with_ns_window(window, |ns_window| {
                let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
                    push_queue.push(());
                });
                let obj: &AnyObject = ns_window;
                // SAFETY: `obj` is our live `NSWindow`, `queue` is `None` (deliver on posting
                // thread), and `block` captures only a `Send + Sync` `Arc<AsyncQueue<()>>`.
                unsafe {
                    NSNotificationCenter::defaultCenter()
                        .addObserverForName_object_queue_usingBlock(
                            Some(NSWindowDidMiniaturizeNotification),
                            Some(obj),
                            None,
                            &block,
                        )
                }
            });
            if token.is_some() {
                let handle = Window::window_handle(window);
                cx.spawn(async move |cx| {
                    loop {
                        queue.next().await;
                        if cx
                            .update_window(handle, |_, window, cx| on_minimize(window, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            MinimizeObserver { token }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (window, on_minimize, cx);
            MinimizeObserver
        }
    }

    pub(super) fn sync(cx: &mut App) -> Result<(), String> {
        let enabled = cx.global::<Settings>().minimize_to_tray;
        if !cx.has_global::<TrayState>() {
            return Ok(());
        }
        let state = cx.global_mut::<TrayState>();
        if enabled {
            if let Some(tray) = &state.tray {
                tray.set_visible(true)
                    .map_err(|error| format!("show tray icon: {error}"))?;
            } else {
                state.tray = Some(build_tray_icon()?);
            }
            state.visible = true;
        } else {
            if let Some(tray) = &state.tray {
                tray.set_visible(false)
                    .map_err(|error| format!("hide tray icon: {error}"))?;
            }
            state.visible = false;
        }
        Ok(())
    }

    pub(super) fn can_hide(cx: &App) -> bool {
        cx.global::<Settings>().minimize_to_tray
            && cx
                .try_global::<TrayState>()
                .is_some_and(|state| state.visible && state.tray.is_some())
    }

    pub(super) fn is_hidden(cx: &App) -> bool {
        cx.try_global::<TrayState>()
            .is_some_and(|state| state.hidden_to_tray)
    }

    pub(super) fn shutdown(cx: &mut App) {
        if cx.has_global::<TrayState>() {
            cx.remove_global::<TrayState>();
        }
    }

    #[cfg(target_os = "macos")]
    fn with_ns_window<R>(
        window: &Window,
        f: impl FnOnce(&objc2_app_kit::NSWindow) -> R,
    ) -> Option<R> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: `window_handle` returns a valid live `NSView` pointer for the duration of `window`.
        let view = unsafe { handle.ns_view.cast::<objc2_app_kit::NSView>().as_ref() };
        let ns_window = view.window()?;
        Some(f(&ns_window))
    }

    #[cfg(windows)]
    fn hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
        let handle = HasWindowHandle::window_handle(window).ok()?;
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            return None;
        };
        Some(handle.hwnd.get() as *mut std::ffi::c_void)
    }

    pub(super) fn is_minimized(window: &Window) -> bool {
        #[cfg(target_os = "macos")]
        {
            with_ns_window(window, |ns_window| ns_window.isMiniaturized()).unwrap_or(false)
        }
        #[cfg(windows)]
        {
            hwnd(window).is_some_and(|hwnd| {
                // SAFETY: `hwnd` is the live Win32 handle borrowed from `window`.
                unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd) != 0 }
            })
        }
    }

    pub(super) fn hide_on_launch(cx: &mut App) {
        if cx.has_global::<TrayState>() {
            let state = cx.global_mut::<TrayState>();
            state.hidden_to_tray = true;
            #[cfg(windows)]
            {
                state.pending_initial_show = true;
            }
        }
        #[cfg(target_os = "macos")]
        cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
    }

    pub(super) fn hide_window(window: &mut Window, cx: &mut App) {
        if cx.has_global::<TrayState>() {
            cx.global_mut::<TrayState>().hidden_to_tray = true;
        }
        #[cfg(target_os = "macos")]
        {
            with_ns_window(window, |ns_window| ns_window.orderOut(None));
            cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
        }
        #[cfg(windows)]
        {
            if let Some(hwnd) = hwnd(window) {
                // SAFETY: `hwnd` is the live Win32 handle borrowed from `window`.
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                    );
                }
            }
        }
    }

    pub(super) fn show_window(window: &mut Window, cx: &mut App) {
        if cx.has_global::<TrayState>() {
            cx.global_mut::<TrayState>().hidden_to_tray = false;
        }
        #[cfg(target_os = "macos")]
        {
            cx.set_activation_policy(gpui_kit::ActivationPolicy::Regular);
            with_ns_window(window, |ns_window| {
                if ns_window.isMiniaturized() {
                    ns_window.deminiaturize(None);
                }
                ns_window.makeKeyAndOrderFront(None);
            });
            window.refresh();
            window.activate_window();
            cx.activate(true);
            cx.defer(|cx| cx.activate(true));
        }
        #[cfg(windows)]
        {
            // When opened with `show: false`, `activate_window()` applies `initial_placement`
            // and shows the window at the restored bounds without flashing `CW_USEDEFAULT`.
            let pending_initial_show = cx.has_global::<TrayState>()
                && std::mem::take(&mut cx.global_mut::<TrayState>().pending_initial_show);
            if !pending_initial_show && let Some(hwnd) = hwnd(window) {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    IsIconic, SW_RESTORE, SW_SHOW, ShowWindow,
                };
                // SAFETY: `hwnd` is the live Win32 handle borrowed from `window`.
                unsafe {
                    let command = if IsIconic(hwnd) != 0 {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    };
                    ShowWindow(hwnd, command);
                }
            }
            window.activate_window();
            cx.activate(true);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use gpui_kit::TestAppContext;

        #[test]
        fn tray_icon_decodes_and_resizes_to_platform_dimensions() {
            let (rgba, width, height) = decode_tray_icon(ICON_PIXELS).unwrap();
            assert_eq!(width, ICON_PIXELS);
            assert_eq!(height, ICON_PIXELS);
            assert_eq!(rgba.len(), (ICON_PIXELS * ICON_PIXELS * 4) as usize);
            assert!(
                Icon::from_rgba_with_scale(rgba, width, height, ICON_SCALE).is_ok(),
                "decoded tray icon must be accepted by tray-icon"
            );
            assert_eq!(
                command_for_menu_id(&MenuId::new(SHOW_MENU_ID)),
                Some(TrayCommand::Show)
            );
            assert_eq!(
                command_for_menu_id(&MenuId::new(SETTINGS_MENU_ID)),
                Some(TrayCommand::OpenSettings)
            );
            assert_eq!(
                command_for_menu_id(&MenuId::new(QUIT_MENU_ID)),
                Some(TrayCommand::Quit)
            );
            assert_eq!(command_for_menu_id(&MenuId::new("unknown")), None);
        }

        #[gpui_kit::test]
        async fn command_queue_delivers_commands_in_order_and_can_hide_requires_active_tray(
            cx: &mut TestAppContext,
        ) {
            let queue = AsyncQueue::new();
            queue.push(TrayCommand::Show);
            queue.push(TrayCommand::OpenSettings);
            queue.push(TrayCommand::Quit);
            assert_eq!(queue.next().await, TrayCommand::Show);
            assert_eq!(queue.next().await, TrayCommand::OpenSettings);
            assert_eq!(queue.next().await, TrayCommand::Quit);

            cx.update(|cx| {
                cx.set_global(Settings::default());
                // Without an active tray icon, hiding must stay disabled so the app cannot become unreachable.
                assert!(!can_hide(cx));
                assert!(sync(cx).is_ok());
                cx.set_global(TrayState {
                    tray: None,
                    visible: true,
                    hidden_to_tray: false,
                    #[cfg(windows)]
                    pending_initial_show: false,
                });
                assert!(!can_hide(cx));
                assert!(!is_hidden(cx));
                hide_on_launch(cx);
                assert!(is_hidden(cx));
                cx.set_global(Settings {
                    minimize_to_tray: false,
                    ..Settings::default()
                });
                assert!(sync(cx).is_ok());
                assert!(!cx.global::<TrayState>().visible);
                shutdown(cx);
                assert!(!cx.has_global::<TrayState>());
            });
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod platform {
    use gpui_kit::{App, Window};

    pub(super) struct MinimizeObserver;

    pub(super) fn observe_minimize(
        _window: &mut Window,
        _on_minimize: impl Fn(&mut Window, &mut App) + 'static,
        _cx: &mut App,
    ) -> MinimizeObserver {
        MinimizeObserver
    }

    pub(super) fn can_hide(_cx: &App) -> bool {
        false
    }

    pub(super) fn is_hidden(_cx: &App) -> bool {
        false
    }

    pub(super) fn is_minimized(_window: &Window) -> bool {
        false
    }

    pub(super) fn hide_on_launch(_cx: &mut App) {}

    pub(super) fn hide_window(_window: &mut Window, _cx: &mut App) {}

    pub(super) fn show_window(window: &mut Window, cx: &mut App) {
        window.activate_window();
        cx.activate(true);
    }

    pub(super) fn shutdown(_cx: &mut App) {}
}

pub(crate) struct MinimizeObserver {
    _inner: platform::MinimizeObserver,
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn init(
    on_command: impl Fn(TrayCommand, &mut App) + 'static,
    cx: &mut App,
) -> Result<(), String> {
    platform::init(on_command, cx)
}

pub(crate) fn observe_minimize(
    window: &mut Window,
    on_minimize: impl Fn(&mut Window, &mut App) + 'static,
    cx: &mut App,
) -> MinimizeObserver {
    MinimizeObserver {
        _inner: platform::observe_minimize(window, on_minimize, cx),
    }
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn sync(cx: &mut App) -> Result<(), String> {
    platform::sync(cx)
}

pub(crate) fn can_hide(cx: &App) -> bool {
    platform::can_hide(cx)
}

pub(crate) fn is_hidden(cx: &App) -> bool {
    platform::is_hidden(cx)
}

pub(crate) fn is_minimized(window: &Window) -> bool {
    platform::is_minimized(window)
}

pub(crate) fn hide_on_launch(cx: &mut App) {
    platform::hide_on_launch(cx);
}

pub(crate) fn hide_window(window: &mut Window, cx: &mut App) {
    platform::hide_window(window, cx);
}

pub(crate) fn show_window(window: &mut Window, cx: &mut App) {
    platform::show_window(window, cx);
}

pub(crate) fn shutdown(cx: &mut App) {
    platform::shutdown(cx);
}
