//! The system's own notifications.

use std::sync::atomic::{AtomicU8, Ordering};

/// What the system lets the app do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Permission {
	/// Nobody has asked the user yet, or the answer is on its way.
	Unknown,
	Allowed,
	Denied,
	/// The app runs in a way that has no notifications.
	Never,
}

static PERMISSION: AtomicU8 = AtomicU8::new(0);

pub fn permission() -> Permission {
	match PERMISSION.load(Ordering::SeqCst) {
		1 => Permission::Allowed,
		2 => Permission::Denied,
		3 => Permission::Never,
		_ => Permission::Unknown,
	}
}

fn found(permission: Permission) {
	let number = match permission {
		Permission::Unknown => 0,
		Permission::Allowed => 1,
		Permission::Denied => 2,
		Permission::Never => 3,
	};
	PERMISSION.store(number, Ordering::SeqCst);
}

/// Once, when the app starts: clicks on a notification open the window.
pub fn start() {
	system::start();
}

/// Reads what the user has chosen in the system's settings. The answer comes a moment later.
pub fn look() {
	system::look();
}

/// Asks the user, once in the life of the app. Later calls change nothing.
pub fn ask() {
	system::ask();
}

/// Shows a line. Nobody waits for it, and a system that refuses is only noted.
pub fn show(text: String) {
	if !cfg!(test) {
		system::show(text);
	}
}

#[cfg(target_os = "macos")]
mod system {
	use std::cell::RefCell;
	use std::ptr::NonNull;

	use block2::{DynBlock, RcBlock};
	use objc2::rc::Retained;
	use objc2::runtime::{Bool, ProtocolObject};
	use objc2::{define_class, msg_send, AllocAnyThread};
	use objc2_foundation::{NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
	use objc2_user_notifications::{
		UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent, UNNotification, UNNotificationPresentationOptions,
		UNNotificationRequest, UNNotificationResponse, UNNotificationSettings, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
	};

	use super::{found, Permission};

	define_class!(
		// SAFETY: NSObject has no rules for its subclasses, and this one keeps nothing.
		#[unsafe(super(NSObject))]
		#[name = "StableChannelsNotifications"]
		struct Clicks;

		unsafe impl NSObjectProtocol for Clicks {}

		unsafe impl UNUserNotificationCenterDelegate for Clicks {
			// The app may still count as active while its window is closed.
			#[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
			fn will_present(&self, _center: &UNUserNotificationCenter, _note: &UNNotification, done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>) {
				done.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List,));
			}

			#[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
			fn clicked(&self, _center: &UNUserNotificationCenter, _response: &UNNotificationResponse, done: &DynBlock<dyn Fn()>) {
				crate::tray::ask_for_window();
				done.call(());
			}
		}
	);

	thread_local! {
		/// The system does not keep it alive.
		static CLICKS: RefCell<Option<Retained<Clicks>>> = const { RefCell::new(None) };
	}

	/// Only inside an app: without one the system ends the process at this call.
	fn center() -> Option<Retained<UNUserNotificationCenter>> {
		NSBundle::mainBundle().bundleIdentifier()?;
		Some(UNUserNotificationCenter::currentNotificationCenter())
	}

	pub fn start() {
		let Some(center) = center() else { return found(Permission::Never) };
		let clicks: Retained<Clicks> = unsafe { msg_send![Clicks::alloc(), init] };
		center.setDelegate(Some(ProtocolObject::from_ref(&*clicks)));
		CLICKS.with(|kept| *kept.borrow_mut() = Some(clicks));
		look();
	}

	pub fn look() {
		let Some(center) = center() else { return };
		center.getNotificationSettingsWithCompletionHandler(&RcBlock::new(|settings: NonNull<UNNotificationSettings>| {
			// SAFETY: the system passes settings that live for the length of this call.
			let status = unsafe { settings.as_ref() }.authorizationStatus();
			found(match status {
				UNAuthorizationStatus::NotDetermined => Permission::Unknown,
				UNAuthorizationStatus::Denied => Permission::Denied,
				_ => Permission::Allowed,
			});
		}));
	}

	pub fn ask() {
		let Some(center) = center() else { return };
		let answered = RcBlock::new(|allowed: Bool, _error: *mut NSError| {
			found(if allowed.as_bool() { Permission::Allowed } else { Permission::Denied });
		});
		center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &answered);
	}

	pub fn show(text: String) {
		let Some(center) = center() else { return };
		let content = UNMutableNotificationContent::new();
		content.setTitle(&NSString::from_str(&text));
		let id = NSString::from_str(&format!("{:?}", std::time::SystemTime::now()));
		let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
		center.addNotificationRequest_withCompletionHandler(&request, None);
	}
}

#[cfg(target_os = "linux")]
mod system {
	use std::collections::HashMap;

	use zbus::blocking::{Connection, Proxy};
	use zbus::zvariant::Value;

	use super::{found, Permission};

	const NAME: &str = "org.freedesktop.Notifications";

	pub fn start() {
		found(Permission::Allowed);
	}

	pub fn look() {}

	pub fn ask() {}

	pub fn show(text: String) {
		std::thread::spawn(move || {
			if let Err(error) = tell(&text) {
				tracing::warn!("no notification: {error}");
			}
		});
	}

	/// Shows it and waits until it is clicked or gone.
	fn tell(text: &str) -> zbus::Result<()> {
		let bus = Connection::session()?;
		let desktop = Proxy::new(&bus, NAME, "/org/freedesktop/Notifications", NAME)?;
		let signals = desktop.receive_all_signals()?;
		let hints = HashMap::from([("desktop-entry", Value::from("stable-channels"))]);
		let actions = ["default", "Open"].as_slice();
		let id: u32 = desktop.call("Notify", &("Stable Channels", 0u32, "stable-channels", text, "", actions, hints, -1i32))?;
		for signal in signals {
			let header = signal.header();
			let name = header.member().map(|name| name.as_str());
			if name == Some("ActionInvoked") && signal.body().deserialize::<(u32, String)>()?.0 == id {
				crate::tray::ask_for_window();
				break;
			}
			if name == Some("NotificationClosed") && signal.body().deserialize::<(u32, u32)>()?.0 == id {
				break;
			}
		}
		Ok(())
	}
}

#[cfg(windows)]
mod system {
	use windows::core::{IInspectable, HSTRING};
	use windows::Data::Xml::Dom::XmlDocument;
	use windows::Foundation::TypedEventHandler;
	use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
	use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastTemplateType};

	use super::{found, Permission};
	use crate::login::APP_ID;

	pub fn start() {
		// The installer gives the Start menu entry the same id, and Windows shows nothing without one.
		if let Err(error) = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID)) } {
			tracing::warn!("no app id: {error}");
		}
		found(Permission::Allowed);
	}

	pub fn look() {}

	pub fn ask() {}

	pub fn show(text: String) {
		std::thread::spawn(move || {
			if let Err(error) = tell(&text) {
				tracing::warn!("no notification: {error}");
			}
		});
	}

	fn tell(text: &str) -> windows::core::Result<()> {
		let page: XmlDocument = ToastNotificationManager::GetTemplateContent(ToastTemplateType::ToastText01)?;
		let line = page.GetElementsByTagName(&HSTRING::from("text"))?.Item(0)?;
		line.AppendChild(&page.CreateTextNode(&HSTRING::from(text))?)?;
		let toast = ToastNotification::CreateToastNotification(&page)?;
		toast.Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(|_, _| {
			crate::tray::ask_for_window();
			Ok(())
		}))?;
		ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&toast)
	}
}
