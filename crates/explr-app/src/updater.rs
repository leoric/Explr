//! Sparkle updates. The framework is loaded at run time from Explr.app/Contents/Frameworks,
//! so `cargo run` and the tests work without it: `start` then returns `None`.

#[cfg(target_os = "macos")]
mod imp {
    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::{AnyClass, AnyObject};
    use objc2::msg_send;
    use objc2_foundation::NSBundle;

    /// An `SPUStandardUpdaterController`. It must stay alive as long as the app.
    pub struct Updater(Retained<AnyObject>);

    impl Updater {
        /// Starts Sparkle's scheduled checks. Call once, on the main thread.
        pub fn start() -> Option<Self> {
            let frameworks = NSBundle::mainBundle().privateFrameworksPath()?;
            let path = frameworks.to_string() + "/Sparkle.framework";
            let bundle = NSBundle::bundleWithPath(&objc2_foundation::NSString::from_str(&path))?;
            // SAFETY: this is the Sparkle framework that was signed into our own app bundle
            if !unsafe { bundle.load() } {
                return None;
            }
            let class = AnyClass::get(c"SPUStandardUpdaterController")?;
            let none: Option<&AnyObject> = None;
            // SAFETY: the selector and argument types match Sparkle's public header
            let controller: Option<Retained<AnyObject>> = unsafe {
                let alloc: Allocated<AnyObject> = msg_send![class, alloc];
                msg_send![alloc, initWithStartingUpdater: true, updaterDelegate: none, userDriverDelegate: none]
            };
            controller.map(Updater)
        }

        /// Shows Sparkle's "Check for Updates" window.
        pub fn check_now(&self) {
            let sender: Option<&AnyObject> = None;
            // SAFETY: `checkForUpdates:` is an action of SPUStandardUpdaterController
            let _: () = unsafe { msg_send![&*self.0, checkForUpdates: sender] };
        }

        fn updater(&self) -> Retained<AnyObject> {
            // SAFETY: `updater` is a non-null property of the controller
            unsafe { msg_send![&*self.0, updater] }
        }

        pub fn checks_automatically(&self) -> bool {
            // SAFETY: a BOOL property of SPUUpdater
            unsafe { msg_send![&*self.updater(), automaticallyChecksForUpdates] }
        }

        pub fn set_checks_automatically(&self, on: bool) {
            // SAFETY: the setter of the same property
            let _: () = unsafe { msg_send![&*self.updater(), setAutomaticallyChecksForUpdates: on] };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    pub enum Updater {}

    impl Updater {
        pub fn start() -> Option<Self> {
            None
        }
        pub fn check_now(&self) {
            match *self {}
        }
        pub fn checks_automatically(&self) -> bool {
            match *self {}
        }
        pub fn set_checks_automatically(&self, _on: bool) {
            match *self {}
        }
    }
}

pub use imp::Updater;
