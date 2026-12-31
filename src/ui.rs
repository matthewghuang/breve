//! Native AppKit UI: multi-display region selection overlay and recording HUD.
//!
//! Both overlays are drawn by small `NSView` subclasses with CoreGraphics.
//! Events are pumped manually (`nextEventMatchingMask:` + `sendEvent:`) so the
//! flow is a straightforward state machine with no nested run loops.

use std::cell::{Cell, RefCell};
use std::io::IsTerminal;
use std::process::Command;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, Sel};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly, Message};
use objc2_app_kit::{
    NSAlert, NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSCellImagePosition,
    NSColor, NSEvent, NSEventMask, NSEventModifierFlags, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSMenu, NSMenuItem, NSScreen,
    NSScreenSaverWindowLevel, NSStatusBar, NSStatusBarButton, NSStatusItem, NSStatusWindowLevel,
    NSStringDrawing, NSVariableStatusItemLength, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGContext;
use objc2_foundation::{
    NSAttributedStringKey, NSDate, NSDefaultRunLoopMode, NSDictionary, NSRect, NSString,
};

use crate::capture::{list_displays, CaptureSpec};
use crate::geometry::{
    full_display_selection, selection_from_cocoa_global, DisplayInfo, RectF, Selection,
};
use crate::permission::ensure_screen_recording_access;
use crate::recording::{
    build_capture_spec, resolve_output_path, RecordConfig, RecordingSession, RecordingSummary,
};

/// Options for interactive mode (no explicit region on the command line).
#[derive(Debug, Clone)]
pub struct InteractiveOptions {
    pub record: RecordConfig,
    pub output: Option<std::path::PathBuf>,
    pub duration: Option<Duration>,
}

#[derive(Debug)]
pub enum InteractiveOutcome {
    Canceled,
    Recorded(RecordingSummary),
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum AppMode {
    /// Selection picker, record once, exit (`breve --select`).
    OneShot,
    /// Resident menu bar app (`breve` / Breve.app).
    MenuBar,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    Selecting,
    Recording,
    Done,
}

struct MenuBarUi {
    status_item: Retained<NSStatusItem>,
    button: Retained<NSStatusBarButton>,
    idle_image: Option<Retained<NSImage>>,
    recording_image: Option<Retained<NSImage>>,
    record_region_item: Retained<NSMenuItem>,
    record_screen_item: Retained<NSMenuItem>,
    stop_item: Retained<NSMenuItem>,
    open_last_item: Retained<NSMenuItem>,
    reveal_last_item: Retained<NSMenuItem>,
}

struct InteractiveControllerIvars {
    mtm: MainThreadMarker,
    mode: AppMode,
    options: InteractiveOptions,
    interrupt: Arc<AtomicBool>,
    phase: Cell<Phase>,
    windows: RefCell<Vec<Retained<NSWindow>>>,
    hud_window: RefCell<Option<Retained<NSWindow>>>,
    hud_view: RefCell<Option<Retained<HudView>>>,
    session: RefCell<Option<RecordingSession>>,
    stop_flag: RefCell<Option<Arc<AtomicBool>>>,
    last_summary: RefCell<Option<RecordingSummary>>,
    menu_bar: RefCell<Option<MenuBarUi>>,
    last_status_title: RefCell<String>,
    quit_after_recording: Cell<bool>,
    error: RefCell<Option<String>>,
    canceled: Cell<bool>,
    monitor: RefCell<Option<Retained<AnyObject>>>,
    primary_height: f64,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements. All state is main-thread-only.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BreveController"]
    #[ivars = InteractiveControllerIvars]
    struct Controller;

    impl Controller {
        #[unsafe(method(recordRegion:))]
        fn menu_record_region(&self, _sender: Option<&AnyObject>) {
            self.on_record_region();
        }

        #[unsafe(method(recordScreen:))]
        fn menu_record_screen(&self, _sender: Option<&AnyObject>) {
            self.on_record_screen();
        }

        #[unsafe(method(stopRecording:))]
        fn menu_stop_recording(&self, _sender: Option<&AnyObject>) {
            self.on_stop_recording();
        }

        #[unsafe(method(openLastGif:))]
        fn menu_open_last_gif(&self, _sender: Option<&AnyObject>) {
            self.on_open_last(false);
        }

        #[unsafe(method(revealLastGif:))]
        fn menu_reveal_last_gif(&self, _sender: Option<&AnyObject>) {
            self.on_open_last(true);
        }

        #[unsafe(method(aboutBreve:))]
        fn menu_about(&self, _sender: Option<&AnyObject>) {
            show_alert(
                self.ivars().mtm,
                &format!("Breve {}", env!("CARGO_PKG_VERSION")),
                "Native screen recorder that exports straight to optimized GIF.\n\n\
                 Record Region… opens the region picker. Click once to capture the whole display, \
                 or drag to select a region. Esc cancels.\n\n\
                 Choose Stop Recording or click the HUD to finish and save the GIF to your Desktop.",
            );
        }

        #[unsafe(method(quitBreve:))]
        fn menu_quit(&self, _sender: Option<&AnyObject>) {
            self.request_quit();
        }
    }
);

impl Controller {
    fn new(
        mtm: MainThreadMarker,
        mode: AppMode,
        options: InteractiveOptions,
        interrupt: Arc<AtomicBool>,
    ) -> Retained<Self> {
        let primary_height = {
            let b = objc2_core_graphics::CGDisplayBounds(objc2_core_graphics::CGMainDisplayID());
            b.size.height
        };
        let ivars = InteractiveControllerIvars {
            mtm,
            mode,
            options,
            interrupt,
            phase: Cell::new(Phase::Idle),
            windows: RefCell::new(Vec::new()),
            hud_window: RefCell::new(None),
            hud_view: RefCell::new(None),
            session: RefCell::new(None),
            stop_flag: RefCell::new(None),
            last_summary: RefCell::new(None),
            menu_bar: RefCell::new(None),
            last_status_title: RefCell::new(String::new()),
            quit_after_recording: Cell::new(false),
            error: RefCell::new(None),
            canceled: Cell::new(false),
            monitor: RefCell::new(None),
            primary_height,
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        // SAFETY: NSObject's init has this signature.
        unsafe { msg_send![super(this), init] }
    }

    fn begin_selection(&self) -> Result<()> {
        let mtm = self.ivars().mtm;
        let app = NSApplication::sharedApplication(mtm);

        let screens = NSScreen::screens(mtm).to_vec();
        if screens.is_empty() {
            bail!("no screens available");
        }
        let displays = list_displays();

        self.remove_monitor();
        self.close_overlay_windows();
        self.ivars().canceled.set(false);
        self.ivars().phase.set(Phase::Selecting);
        self.refresh_menu();
        let this = self.retain();

        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);

        let mut windows = Vec::with_capacity(screens.len());
        for screen in screens {
            let frame = screen.frame();
            let display_id = screen.CGDirectDisplayID();
            let display = displays
                .iter()
                .copied()
                .find(|d| d.id == display_id)
                .unwrap_or_else(|| {
                    let b = objc2_core_graphics::CGDisplayBounds(display_id);
                    DisplayInfo {
                        id: display_id,
                        bounds: RectF::new(b.origin.x, b.origin.y, b.size.width, b.size.height),
                        pixel_width: objc2_core_graphics::CGDisplayPixelsWide(display_id) as u32,
                        pixel_height: objc2_core_graphics::CGDisplayPixelsHigh(display_id) as u32,
                        is_main: display_id == objc2_core_graphics::CGMainDisplayID(),
                    }
                });

            let window = unsafe {
                NSWindow::initWithContentRect_styleMask_backing_defer(
                    NSWindow::alloc(mtm),
                    frame,
                    NSWindowStyleMask::Borderless,
                    NSBackingStoreType::Buffered,
                    false,
                )
            };
            window.setOpaque(false);
            window.setBackgroundColor(Some(&NSColor::clearColor()));
            window.setHasShadow(false);
            window.setLevel(NSScreenSaverWindowLevel);
            window.setIgnoresMouseEvents(false);
            window.setAcceptsMouseMovedEvents(false);
            unsafe { window.setReleasedWhenClosed(false) };
            window.setHidesOnDeactivate(false);
            window.setCollectionBehavior(
                NSWindowCollectionBehavior::CanJoinAllSpaces
                    | NSWindowCollectionBehavior::Stationary
                    | NSWindowCollectionBehavior::FullScreenAuxiliary
                    | NSWindowCollectionBehavior::IgnoresCycle,
            );

            let view = SelectionView::new(mtm, this.clone(), display, frame);
            window.setContentView(Some(&view));
            window.makeKeyAndOrderFront(None);
            window.makeFirstResponder(Some(&view));
            window.displayIfNeeded();
            windows.push(window);
        }
        *this.ivars().windows.borrow_mut() = windows;

        // Local key monitor so Escape works even when a borderless window is
        // not the key window.
        let controller = this.clone();
        let block: RcBlock<dyn Fn(NonNull<NSEvent>) -> *mut NSEvent> =
            RcBlock::new(move |event: NonNull<NSEvent>| {
                let ev = unsafe { event.as_ref() };
                if ev.keyCode() == 53 {
                    controller.handle_escape();
                    std::ptr::null_mut()
                } else {
                    event.as_ptr()
                }
            });
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &block)
        };
        *this.ivars().monitor.borrow_mut() = monitor;

        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        Ok(())
    }

    fn phase(&self) -> Phase {
        self.ivars().phase.get()
    }

    fn take_error(&self) -> Option<String> {
        self.ivars().error.borrow_mut().take()
    }

    fn was_canceled(&self) -> bool {
        self.ivars().canceled.get()
    }

    fn take_summary(&self) -> Option<RecordingSummary> {
        self.ivars().last_summary.borrow_mut().take()
    }

    fn handle_escape(&self) {
        match self.ivars().phase.get() {
            Phase::Selecting => self.cancel_selection(),
            Phase::Recording => {
                if let Some(session) = self.ivars().session.borrow().as_ref() {
                    session.request_stop();
                }
            }
            Phase::Idle | Phase::Done => {}
        }
    }

    fn cancel_selection(&self) {
        if self.ivars().phase.get() != Phase::Selecting {
            return;
        }
        self.ivars().canceled.set(true);
        self.close_overlay_windows();
        // Monitor removal is deferred to `tick`/`cleanup`: Esc may be handled
        // from inside the local key monitor callback.
        match self.ivars().mode {
            AppMode::OneShot => self.ivars().phase.set(Phase::Done),
            AppMode::MenuBar => {
                self.ivars().phase.set(Phase::Idle);
                self.update_status_idle();
                self.refresh_menu();
            }
        }
    }

    fn abort_session(&self) {
        let session = self.ivars().session.borrow_mut().take();
        drop(session);
        self.ivars().stop_flag.borrow_mut().take();
    }

    fn fail(&self, message: String) {
        {
            let mut slot = self.ivars().error.borrow_mut();
            if slot.is_none() {
                *slot = Some(message);
            }
        }
        self.remove_monitor();
        self.close_overlay_windows();
        self.close_hud();
        self.abort_session();
        match self.ivars().mode {
            AppMode::OneShot => self.ivars().phase.set(Phase::Done),
            AppMode::MenuBar => {
                let quitting = self.ivars().quit_after_recording.get();
                self.ivars()
                    .phase
                    .set(if quitting { Phase::Done } else { Phase::Idle });
                self.update_status_idle();
                self.refresh_menu();
            }
        }
    }

    fn remove_monitor(&self) {
        if let Some(monitor) = self.ivars().monitor.borrow_mut().take() {
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }

    fn close_overlay_windows(&self) {
        let windows: Vec<Retained<NSWindow>> =
            std::mem::take(&mut *self.ivars().windows.borrow_mut());
        for window in windows {
            window.orderOut(None);
            window.close();
        }
    }

    fn close_hud(&self) {
        if let Some(window) = self.ivars().hud_window.borrow_mut().take() {
            window.orderOut(None);
            window.close();
        }
        self.ivars().hud_view.borrow_mut().take();
    }

    fn start_recording(&self, display: DisplayInfo, selection: Selection) -> Result<()> {
        let opts = self.ivars().options.clone();
        let spec: CaptureSpec = build_capture_spec(&display, selection, &opts.record)?;
        let output = resolve_output_path(opts.output.as_deref())?;
        let session = RecordingSession::start(spec, opts.record.dither, output)?;

        let stop_flag = session.stop_flag();
        *self.ivars().stop_flag.borrow_mut() = Some(stop_flag);
        *self.ivars().session.borrow_mut() = Some(session);
        self.ivars().quit_after_recording.set(false);
        self.ivars().phase.set(Phase::Recording);
        self.show_hud(display.id)?;
        self.update_status_recording(Duration::ZERO);
        self.refresh_menu();

        // Give focus back to the app the user was recording.
        NSApplication::sharedApplication(self.ivars().mtm).deactivate();
        Ok(())
    }

    /// Called by a [`SelectionView`] when the user finishes a drag/click.
    fn selection_confirmed(this: &Retained<Self>, display: DisplayInfo, cocoa_rect: Option<RectF>) {
        if this.ivars().phase.get() != Phase::Selecting {
            return;
        }
        this.remove_monitor();
        // Remove the overlay before capture starts. Breve's own windows are
        // excluded from capture too, so no overlay can leak into the GIF.
        this.close_overlay_windows();

        let selection = match cocoa_rect {
            Some(rect) => {
                match selection_from_cocoa_global(&display, rect, this.ivars().primary_height) {
                    Some(sel) => sel,
                    None => {
                        this.fail("selection is empty".to_string());
                        return;
                    }
                }
            }
            None => full_display_selection(&display),
        };
        if let Err(err) = this.start_recording(display, selection) {
            this.fail(format!("{err:#}"));
        }
    }

    fn on_record_region(&self) {
        if self.ivars().mode != AppMode::MenuBar || self.ivars().phase.get() != Phase::Idle {
            return;
        }
        self.ivars().error.borrow_mut().take();
        self.ivars().canceled.set(false);
        if let Err(err) = ensure_screen_recording_access() {
            self.fail(format!("{err:#}"));
            return;
        }
        if let Err(err) = self.begin_selection() {
            self.fail(format!("{err:#}"));
        }
    }

    fn on_record_screen(&self) {
        if self.ivars().mode != AppMode::MenuBar || self.ivars().phase.get() != Phase::Idle {
            return;
        }
        self.ivars().error.borrow_mut().take();
        self.ivars().canceled.set(false);
        if let Err(err) = ensure_screen_recording_access() {
            self.fail(format!("{err:#}"));
            return;
        }
        let displays = list_displays();
        let Some(display) = displays
            .iter()
            .copied()
            .find(|d| d.is_main)
            .or_else(|| displays.first().copied())
        else {
            self.fail("No active display found.".to_string());
            return;
        };
        let selection = full_display_selection(&display);
        if let Err(err) = self.start_recording(display, selection) {
            self.fail(format!("{err:#}"));
        }
    }

    fn on_stop_recording(&self) {
        self.stop_session();
    }

    fn stop_session(&self) {
        if let Some(session) = self.ivars().session.borrow().as_ref() {
            session.request_stop();
        }
    }

    fn on_open_last(&self, reveal: bool) {
        let path = self
            .ivars()
            .last_summary
            .borrow()
            .as_ref()
            .map(|summary| summary.path.clone());
        let Some(path) = path else {
            return;
        };
        let mut command = Command::new("/usr/bin/open");
        if reveal {
            command.arg("-R");
        }
        command.arg(&path);
        if let Err(err) = command.spawn() {
            self.fail(format!("Could not open {}: {err}", path.display()));
        }
    }

    fn request_quit(&self) {
        if self.ivars().mode == AppMode::OneShot {
            if self.ivars().phase.get() == Phase::Recording {
                self.stop_session();
            } else {
                self.ivars().phase.set(Phase::Done);
            }
            return;
        }
        match self.ivars().phase.get() {
            Phase::Selecting => {
                self.cancel_selection();
                self.ivars().phase.set(Phase::Done);
            }
            Phase::Recording => {
                self.ivars().quit_after_recording.set(true);
                self.stop_session();
            }
            Phase::Idle | Phase::Done => self.ivars().phase.set(Phase::Done),
        }
    }

    fn install_menu_bar(&self) -> Result<()> {
        let mtm = self.ivars().mtm;
        let target = any_ref(self);
        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);
        let button = status_item
            .button(mtm)
            .ok_or_else(|| anyhow!("failed to create menu bar button"))?;
        button.setImagePosition(NSCellImagePosition::ImageLeading);

        let idle_image = symbol_image("record.circle", "Breve");
        let recording_image = symbol_image("record.circle.fill", "Recording");

        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Breve"));
        menu.setAutoenablesItems(false);

        let record_region_item = menu_item(mtm, "Record Region…", sel!(recordRegion:), target, "");
        let record_screen_item = menu_item(mtm, "Record Screen", sel!(recordScreen:), target, "");
        let stop_item = menu_item(mtm, "Stop Recording", sel!(stopRecording:), target, "");
        let open_last_item = menu_item(mtm, "Open Last GIF", sel!(openLastGif:), target, "");
        let reveal_last_item = menu_item(
            mtm,
            "Show Last GIF in Finder",
            sel!(revealLastGif:),
            target,
            "",
        );
        let about_item = menu_item(mtm, "About Breve", sel!(aboutBreve:), target, "");
        let quit_item = menu_item(mtm, "Quit Breve", sel!(quitBreve:), target, "q");
        quit_item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);

        for item in [&record_region_item, &record_screen_item, &stop_item] {
            menu.addItem(item);
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&open_last_item);
        menu.addItem(&reveal_last_item);
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        menu.addItem(&about_item);
        menu.addItem(&quit_item);

        status_item.setMenu(Some(&menu));
        status_item.setVisible(true);
        *self.ivars().menu_bar.borrow_mut() = Some(MenuBarUi {
            status_item,
            button,
            idle_image,
            recording_image,
            record_region_item,
            record_screen_item,
            stop_item,
            open_last_item,
            reveal_last_item,
        });
        self.update_status_idle();
        self.refresh_menu();
        Ok(())
    }

    fn refresh_menu(&self) {
        let menu_bar = self.ivars().menu_bar.borrow();
        let Some(ui) = menu_bar.as_ref() else {
            return;
        };
        let phase = self.ivars().phase.get();
        let idle = phase == Phase::Idle;
        let recording = phase == Phase::Recording;
        let has_last = self.ivars().last_summary.borrow().is_some();
        ui.record_region_item.setEnabled(idle);
        ui.record_screen_item.setEnabled(idle);
        ui.stop_item.setHidden(!recording);
        ui.stop_item.setEnabled(recording);
        ui.open_last_item.setEnabled(has_last);
        ui.reveal_last_item.setEnabled(has_last);
    }

    fn update_status_idle(&self) {
        let menu_bar = self.ivars().menu_bar.borrow();
        let Some(ui) = menu_bar.as_ref() else {
            return;
        };
        match &ui.idle_image {
            Some(image) => {
                ui.button.setImage(Some(image));
                ui.button.setTitle(&NSString::from_str(""));
            }
            None => {
                ui.button.setImage(None);
                ui.button.setTitle(&NSString::from_str("Breve"));
            }
        }
        self.ivars().last_status_title.borrow_mut().clear();
        let tooltip = {
            let last = self.ivars().last_summary.borrow();
            match last
                .as_ref()
                .and_then(|summary| summary.path.file_name())
                .and_then(|name| name.to_str())
            {
                Some(name) => format!("Breve — last GIF: {name}"),
                None => "Breve — record screen to GIF".to_string(),
            }
        };
        ui.button.setToolTip(Some(&NSString::from_str(&tooltip)));
    }

    fn update_status_recording(&self, elapsed: Duration) {
        let title = format_elapsed(elapsed);
        {
            let mut last = self.ivars().last_status_title.borrow_mut();
            if *last == title {
                return;
            }
            *last = title.clone();
        }
        let menu_bar = self.ivars().menu_bar.borrow();
        let Some(ui) = menu_bar.as_ref() else {
            return;
        };
        match &ui.recording_image {
            Some(image) => {
                ui.button.setImage(Some(image));
                ui.button.setTitle(&NSString::from_str(&title));
            }
            None => {
                ui.button.setImage(None);
                ui.button
                    .setTitle(&NSString::from_str(&format!("● {title}")));
            }
        }
        ui.button.setToolTip(Some(&NSString::from_str(
            "Recording — click Stop Recording to finish",
        )));
    }

    fn show_hud(&self, display_id: u32) -> Result<()> {
        let mtm = self.ivars().mtm;
        let screens = NSScreen::screens(mtm).to_vec();
        let screen = screens
            .iter()
            .find(|s| s.CGDirectDisplayID() == display_id)
            .cloned()
            .or_else(|| NSScreen::mainScreen(mtm));
        let Some(screen) = screen else {
            bail!("no screen for recording HUD");
        };
        let visible = screen.visibleFrame();
        let width = 286.0;
        let height = 44.0;
        let x = visible.origin.x + visible.size.width - width - 16.0;
        let y = visible.origin.y + visible.size.height - height - 12.0;

        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(CGPoint::new(x, y), CGSize::new(width, height)),
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setLevel(NSStatusWindowLevel);
        window.setIgnoresMouseEvents(false);
        unsafe { window.setReleasedWhenClosed(false) };
        window.setHidesOnDeactivate(false);
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let stop_flag = self
            .ivars()
            .stop_flag
            .borrow()
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let view = HudView::new(mtm, width, height, stop_flag);
        window.setContentView(Some(&view));
        window.orderFront(None);
        window.displayIfNeeded();

        *self.ivars().hud_window.borrow_mut() = Some(window);
        *self.ivars().hud_view.borrow_mut() = Some(view);
        Ok(())
    }

    fn tick(&self) {
        if self.ivars().phase.get() != Phase::Selecting {
            self.remove_monitor();
        }

        if self.ivars().mode == AppMode::MenuBar && self.ivars().interrupt.load(Ordering::SeqCst) {
            match self.ivars().phase.get() {
                Phase::Idle => {
                    self.ivars().phase.set(Phase::Done);
                    return;
                }
                Phase::Selecting => {
                    self.cancel_selection();
                    self.ivars().phase.set(Phase::Done);
                    self.remove_monitor();
                    return;
                }
                Phase::Recording => {
                    if !self.ivars().quit_after_recording.get() {
                        self.ivars().quit_after_recording.set(true);
                        self.stop_session();
                    }
                    // Fall through so an already-requested stop finishes now.
                }
                Phase::Done => return,
            }
        }

        match self.ivars().phase.get() {
            Phase::Idle | Phase::Done => {}
            Phase::Selecting => {
                if self.ivars().mode == AppMode::OneShot
                    && self.ivars().interrupt.load(Ordering::SeqCst)
                {
                    self.cancel_selection();
                    self.remove_monitor();
                }
            }
            Phase::Recording => {
                let (elapsed, stop_now, capture_error) = {
                    let session = self.ivars().session.borrow();
                    match session.as_ref() {
                        Some(s) => {
                            let elapsed = s.elapsed();
                            let timed_out = self
                                .ivars()
                                .options
                                .duration
                                .map(|d| elapsed >= d)
                                .unwrap_or(false);
                            let stop_now = s.is_stop_requested()
                                || timed_out
                                || (self.ivars().mode == AppMode::OneShot
                                    && self.ivars().interrupt.load(Ordering::SeqCst));
                            (elapsed, stop_now, s.capture_error())
                        }
                        None => (Duration::ZERO, true, None),
                    }
                };

                if let Some(err) = capture_error {
                    self.fail(err);
                    return;
                }
                if stop_now {
                    self.finish_recording();
                    return;
                }
                if let Some(view) = self.ivars().hud_view.borrow().as_ref() {
                    view.set_elapsed(elapsed.as_secs_f64());
                    view.setNeedsDisplay(true);
                }
                if let Some(window) = self.ivars().hud_window.borrow().as_ref() {
                    window.displayIfNeeded();
                }
                self.update_status_recording(elapsed);
            }
        }
    }

    fn finish_recording(&self) {
        self.close_hud();
        self.ivars().stop_flag.borrow_mut().take();
        let session = self.ivars().session.borrow_mut().take();
        let mut summary = None;
        let mut failure = None;
        if let Some(session) = session {
            match session.finish() {
                Ok(done) => summary = Some(done),
                Err(err) => failure = Some(format!("{err:#}")),
            }
        }
        if let Some(err) = failure {
            self.fail(err);
            return;
        }
        if let Some(summary) = summary {
            *self.ivars().last_summary.borrow_mut() = Some(summary);
        }
        match self.ivars().mode {
            AppMode::OneShot => self.ivars().phase.set(Phase::Done),
            AppMode::MenuBar => {
                let quitting = self.ivars().quit_after_recording.get();
                self.ivars()
                    .phase
                    .set(if quitting { Phase::Done } else { Phase::Idle });
                self.update_status_idle();
                self.refresh_menu();
            }
        }
    }

    fn cleanup(&self) {
        self.remove_monitor();
        self.close_overlay_windows();
        self.close_hud();
        self.abort_session();
        if let Some(ui) = self.ivars().menu_bar.borrow_mut().take() {
            NSStatusBar::systemStatusBar().removeStatusItem(&ui.status_item);
        }
    }
}

// ---------------------------------------------------------------------------
// Menu bar helpers
// ---------------------------------------------------------------------------

fn format_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    format!("{}:{:02}", total / 60, total % 60)
}

fn symbol_image(name: &str, description: &str) -> Option<Retained<NSImage>> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        Some(&NSString::from_str(description)),
    )?;
    image.setTemplate(true);
    Some(image)
}

fn menu_item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    target: &AnyObject,
    key_equivalent: &str,
) -> Retained<NSMenuItem> {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key_equivalent),
        )
    };
    unsafe { item.setTarget(Some(target)) };
    item
}

// ---------------------------------------------------------------------------
// Selection overlay view
// ---------------------------------------------------------------------------

struct SelectionViewIvars {
    controller: Retained<Controller>,
    display: DisplayInfo,
    selecting: Cell<bool>,
    done: Cell<bool>,
    start: Cell<CGPoint>,
    current: Cell<CGPoint>,
}

define_class!(
    // SAFETY: NSView subclass with main-thread-only state.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BreveSelectionView"]
    #[ivars = SelectionViewIvars]
    struct SelectionView;

    impl SelectionView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            self.render();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            if self.ivars().done.get() {
                return;
            }
            let p = self.clamped_local_point(event);
            self.ivars().start.set(p);
            self.ivars().current.set(p);
            self.ivars().selecting.set(true);
            self.refresh();
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if !self.ivars().selecting.get() || self.ivars().done.get() {
                return;
            }
            let p = self.clamped_local_point(event);
            self.ivars().current.set(p);
            self.refresh();
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            if !self.ivars().selecting.get() || self.ivars().done.get() {
                return;
            }
            let p = self.clamped_local_point(event);
            self.ivars().current.set(p);
            self.ivars().done.set(true);
            self.ivars().selecting.set(false);

            let a = self.ivars().start.get();
            let b = self.ivars().current.get();
            let w = (b.x - a.x).abs();
            let h = (b.y - a.y).abs();
            let display = self.ivars().display;

            let cocoa_rect = if w < 3.0 || h < 3.0 {
                None
            } else {
                let window = self.window();
                let origin = window.as_ref().map(|w| w.frame().origin).unwrap_or(CGPoint::ZERO);
                let x = a.x.min(b.x);
                let y = a.y.min(b.y);
                Some(RectF::new(
                    origin.x + x,
                    origin.y + y,
                    w,
                    h,
                ))
            };
            let controller = self.ivars().controller.clone();
            // The controller closes the overlay windows inside this call,
            // which would otherwise drop this window and view while their
            // methods are still on the stack.
            let _window_keep = self.window();
            Controller::selection_confirmed(&controller, display, cocoa_rect);
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if event.keyCode() == 53 {
                self.ivars().controller.handle_escape();
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            let cursor = objc2_app_kit::NSCursor::crosshairCursor();
            self.addCursorRect_cursor(self.bounds(), &cursor);
        }
    }
);

impl SelectionView {
    fn new(
        mtm: MainThreadMarker,
        controller: Retained<Controller>,
        display: DisplayInfo,
        screen_frame: NSRect,
    ) -> Retained<Self> {
        let ivars = SelectionViewIvars {
            controller,
            display,
            selecting: Cell::new(false),
            done: Cell::new(false),
            start: Cell::new(CGPoint::ZERO),
            current: Cell::new(CGPoint::ZERO),
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let frame = NSRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(screen_frame.size.width, screen_frame.size.height),
        );
        // SAFETY: NSView's initWithFrame: has this signature.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn clamped_local_point(&self, event: &NSEvent) -> CGPoint {
        let loc = event.locationInWindow();
        let p = self.convertPoint_fromView(loc, None);
        let bounds = self.bounds();
        CGPoint::new(
            p.x.clamp(0.0, bounds.size.width),
            p.y.clamp(0.0, bounds.size.height),
        )
    }

    fn refresh(&self) {
        self.setNeedsDisplay(true);
        self.displayIfNeeded();
    }

    fn current_selection_rect(&self) -> CGRect {
        let a = self.ivars().start.get();
        let b = self.ivars().current.get();
        let x = a.x.min(b.x);
        let y = a.y.min(b.y);
        CGRect::new(
            CGPoint::new(x, y),
            CGSize::new((b.x - a.x).abs(), (b.y - a.y).abs()),
        )
    }

    fn render(&self) {
        let Some(gc) = NSGraphicsContext::currentContext() else {
            return;
        };
        let ctx = gc.CGContext();
        let ctx_ref = Some(&*ctx);
        let bounds = self.bounds();
        let w = bounds.size.width;
        let h = bounds.size.height;

        if !self.ivars().selecting.get() || self.ivars().done.get() {
            // Dim the whole display and draw instructions.
            CGContext::set_rgb_fill_color(ctx_ref, 0.0, 0.0, 0.0, 0.42);
            CGContext::fill_rect(ctx_ref, bounds);

            let title_font = NSFont::boldSystemFontOfSize(22.0);
            let sub_font = NSFont::systemFontOfSize(14.0);
            let white = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.96);
            let soft = NSColor::colorWithSRGBRed_green_blue_alpha(0.85, 0.87, 0.92, 0.92);

            let title = TextBox::new("Click and drag to select a region", &title_font, &white);
            let sub = TextBox::new(
                "Click once to capture the whole display  ·  Esc to cancel",
                &sub_font,
                &soft,
            );
            let cx = w / 2.0;
            let cy = h / 2.0;
            title.draw(cx - title.size.width / 2.0, cy + 8.0);
            sub.draw(cx - sub.size.width / 2.0, cy - sub.size.height - 8.0);
            return;
        }

        let sel = self.current_selection_rect();
        let sx = sel.origin.x;
        let sy = sel.origin.y;
        let sw = sel.size.width;
        let sh = sel.size.height;
        let sel_max_x = sx + sw;
        let sel_max_y = sy + sh;

        // Dim the four areas around the selection.
        CGContext::set_rgb_fill_color(ctx_ref, 0.0, 0.0, 0.0, 0.42);
        let dims = [
            CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(sx.max(0.0), h)),
            CGRect::new(
                CGPoint::new(sel_max_x, 0.0),
                CGSize::new((w - sel_max_x).max(0.0), h),
            ),
            CGRect::new(CGPoint::new(sx, 0.0), CGSize::new(sw, sy.max(0.0))),
            CGRect::new(
                CGPoint::new(sx, sel_max_y),
                CGSize::new(sw, (h - sel_max_y).max(0.0)),
            ),
        ];
        for rect in dims {
            if rect.size.width > 0.0 && rect.size.height > 0.0 {
                CGContext::fill_rect(ctx_ref, rect);
            }
        }

        // White selection border with a subtle dark outline for contrast.
        CGContext::set_rgb_stroke_color(ctx_ref, 0.0, 0.0, 0.0, 0.55);
        CGContext::set_line_width(ctx_ref, 3.0);
        CGContext::stroke_rect(ctx_ref, sel);
        CGContext::set_rgb_stroke_color(ctx_ref, 1.0, 1.0, 1.0, 0.98);
        CGContext::set_line_width(ctx_ref, 1.5);
        CGContext::stroke_rect(ctx_ref, sel);

        // Size badge above the selection (or inside if there is no room).
        let (sx_scale, sy_scale) = self.ivars().display.pixel_scale();
        let px_w = (sw * sx_scale).round().max(0.0) as u32;
        let px_h = (sh * sy_scale).round().max(0.0) as u32;
        let badge_text = format!("{px_w} × {px_h} px");
        let font = NSFont::boldSystemFontOfSize(13.0);
        let white = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 0.97);
        let text = TextBox::new(&badge_text, &font, &white);
        let pad_x = 8.0;
        let pad_y = 4.0;
        let bw = text.size.width + pad_x * 2.0;
        let bh = text.size.height + pad_y * 2.0;
        let bx = sx.clamp(0.0, (w - bw).max(0.0));
        let by = if sel_max_y + 6.0 + bh <= h {
            sel_max_y + 6.0
        } else if sy - 6.0 - bh >= 0.0 {
            sy - 6.0 - bh
        } else {
            (sy + sh - bh - 6.0).clamp(0.0, (h - bh).max(0.0))
        };
        CGContext::set_rgb_fill_color(ctx_ref, 0.05, 0.06, 0.08, 0.86);
        CGContext::fill_rect(
            ctx_ref,
            CGRect::new(CGPoint::new(bx, by), CGSize::new(bw, bh)),
        );
        text.draw(bx + pad_x, by + pad_y);
    }
}

// ---------------------------------------------------------------------------
// Recording HUD view
// ---------------------------------------------------------------------------

struct HudViewIvars {
    stop_flag: Arc<AtomicBool>,
    elapsed: Cell<f64>,
    width: f64,
    height: f64,
}

define_class!(
    // SAFETY: NSView subclass with main-thread-only state.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BreveHudView"]
    #[ivars = HudViewIvars]
    struct HudView;

    impl HudView {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty_rect: NSRect) {
            self.render();
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            self.ivars().stop_flag.store(true, Ordering::SeqCst);
            self.setNeedsDisplay(true);
            self.displayIfNeeded();
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if event.keyCode() == 53 {
                self.ivars().stop_flag.store(true, Ordering::SeqCst);
            }
        }
    }
);

impl HudView {
    fn new(
        mtm: MainThreadMarker,
        width: f64,
        height: f64,
        stop_flag: Arc<AtomicBool>,
    ) -> Retained<Self> {
        let ivars = HudViewIvars {
            stop_flag,
            elapsed: Cell::new(0.0),
            width,
            height,
        };
        let this = Self::alloc(mtm).set_ivars(ivars);
        let frame = NSRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width, height));
        // SAFETY: NSView's initWithFrame: has this signature.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_elapsed(&self, seconds: f64) {
        self.ivars().elapsed.set(seconds);
    }

    fn render(&self) {
        let Some(gc) = NSGraphicsContext::currentContext() else {
            return;
        };
        let ctx = gc.CGContext();
        let ctx_ref = Some(&*ctx);
        let w = self.ivars().width;
        let h = self.ivars().height;
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));

        // Card background.
        CGContext::set_rgb_fill_color(ctx_ref, 0.07, 0.08, 0.10, 0.90);
        CGContext::fill_rect(ctx_ref, bounds);
        CGContext::set_rgb_stroke_color(ctx_ref, 1.0, 1.0, 1.0, 0.18);
        CGContext::set_line_width(ctx_ref, 1.0);
        CGContext::stroke_rect(ctx_ref, bounds);

        // Recording dot.
        CGContext::set_rgb_fill_color(ctx_ref, 0.96, 0.27, 0.27, 1.0);
        CGContext::fill_ellipse_in_rect(
            ctx_ref,
            CGRect::new(
                CGPoint::new(14.0, (h - 10.0) / 2.0),
                CGSize::new(10.0, 10.0),
            ),
        );

        // Elapsed time.
        let elapsed = self.ivars().elapsed.get().max(0.0);
        let minutes = (elapsed / 60.0).floor() as u64;
        let seconds = elapsed % 60.0;
        let time_text = format!("{minutes}:{seconds:04.1}");
        let time_font = NSFont::boldSystemFontOfSize(15.0);
        let white = NSColor::colorWithSRGBRed_green_blue_alpha(1.0, 1.0, 1.0, 1.0);
        let time = TextBox::new(&time_text, &time_font, &white);
        time.draw(32.0, (h - time.size.height) / 2.0 + 0.5);

        // Stop hint, right aligned.
        let hint_font = NSFont::systemFontOfSize(12.0);
        let gray = NSColor::colorWithSRGBRed_green_blue_alpha(0.78, 0.81, 0.88, 0.95);
        let hint = TextBox::new("Click to stop", &hint_font, &gray);
        hint.draw(
            w - 14.0 - hint.size.width,
            (h - hint.size.height) / 2.0 + 0.5,
        );
    }
}

// ---------------------------------------------------------------------------
// Text helper
// ---------------------------------------------------------------------------

struct TextBox {
    ns: Retained<NSString>,
    attrs: Retained<NSDictionary<NSAttributedStringKey, AnyObject>>,
    size: CGSize,
}

impl TextBox {
    fn new(text: &str, font: &NSFont, color: &NSColor) -> Self {
        let ns = NSString::from_str(text);
        let font_obj = any_ref(font);
        let color_obj = any_ref(color);
        let attrs: Retained<NSDictionary<NSAttributedStringKey, AnyObject>> =
            NSDictionary::from_slices(
                &[unsafe { NSFontAttributeName }, unsafe {
                    NSForegroundColorAttributeName
                }],
                &[font_obj, color_obj],
            );
        let size = unsafe { ns.sizeWithAttributes(Some(&attrs)) };
        Self { ns, attrs, size }
    }

    fn draw(&self, x: f64, y: f64) {
        let rect = CGRect::new(CGPoint::new(x, y), self.size);
        unsafe {
            self.ns.drawInRect_withAttributes(rect, Some(&self.attrs));
        }
    }
}

fn any_ref<T>(obj: &T) -> &AnyObject {
    unsafe { &*(obj as *const T as *const AnyObject) }
}

// ---------------------------------------------------------------------------
// Run loop
// ---------------------------------------------------------------------------

/// Run the one-shot selection overlay (`breve --select`), record, and exit
/// when the user stops (HUD click / Esc / Ctrl-C) or `duration` elapses.
///
/// Returns `Canceled` when the user canceled selection.
pub fn run_interactive(
    options: InteractiveOptions,
    interrupt: Arc<AtomicBool>,
) -> Result<InteractiveOutcome> {
    let Some(mtm) = MainThreadMarker::new() else {
        bail!("the interactive UI must run on the main thread");
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    // Ask for Screen Recording access before showing the overlay so the user
    // does not select a region only to be told permission is missing.
    if let Err(err) = ensure_screen_recording_access() {
        if !std::io::stderr().is_terminal() {
            show_alert(
                mtm,
                "Screen Recording Permission Required",
                &format!("{err:#}"),
            );
        }
        return Err(err);
    }

    let controller = Controller::new(mtm, AppMode::OneShot, options, interrupt);
    controller.begin_selection()?;

    loop {
        if controller.phase() == Phase::Done {
            break;
        }
        let until = NSDate::dateWithTimeIntervalSinceNow(0.05);
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&until),
            unsafe { NSDefaultRunLoopMode },
            true,
        ) {
            app.sendEvent(&event);
        }
        controller.tick();
    }

    controller.cleanup();

    if let Some(err) = controller.take_error() {
        if !std::io::stderr().is_terminal() {
            show_alert(mtm, "Recording failed", &err);
        }
        return Err(anyhow!(err));
    }
    if controller.was_canceled() {
        return Ok(InteractiveOutcome::Canceled);
    }
    let Some(summary) = controller.take_summary() else {
        bail!("recording session disappeared");
    };
    Ok(InteractiveOutcome::Recorded(summary))
}

/// Run the resident menu bar app (`breve` / Breve.app) until the user chooses
/// Quit Breve, presses Ctrl-C, or terminates the process.
pub fn run_menu_bar(options: InteractiveOptions, interrupt: Arc<AtomicBool>) -> Result<()> {
    let Some(mtm) = MainThreadMarker::new() else {
        bail!("the menu bar UI must run on the main thread");
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();

    let controller = Controller::new(mtm, AppMode::MenuBar, options, interrupt);
    if let Err(err) = controller.install_menu_bar() {
        controller.cleanup();
        return Err(err);
    }

    loop {
        if controller.phase() == Phase::Done {
            break;
        }
        let interval = if controller.phase() == Phase::Idle {
            0.25
        } else {
            0.05
        };
        let until = NSDate::dateWithTimeIntervalSinceNow(interval);
        if let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(
            NSEventMask::Any,
            Some(&until),
            unsafe { NSDefaultRunLoopMode },
            true,
        ) {
            app.sendEvent(&event);
        }
        controller.tick();
        if let Some(err) = controller.take_error() {
            show_alert(mtm, "Breve", &err);
        }
    }

    controller.cleanup();
    Ok(())
}

fn show_alert(mtm: MainThreadMarker, title: &str, message: &str) {
    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    let _ = alert.runModal();
}
