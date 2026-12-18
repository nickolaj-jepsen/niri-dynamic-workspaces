//! Desktop notifications, for failures that happen where no one reads stderr.
//!
//! A direct `Notify` call rather than `gio::Notification`, which reports no
//! completion, so a process about to exit could lose it, and whose click
//! activates the application.

use std::collections::HashMap;

use gtk4::prelude::*;

const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

/// How long a process may outlive its work for a service that is slow to
/// answer; one that D-Bus starts first needs a moment.
const TIMEOUT_MS: i32 = 3000;

/// The arguments of `Notify`. Without actions, a click only dismisses it.
fn parameters(summary: &str, body: &str) -> glib::Variant {
    (
        env!("CARGO_PKG_NAME"),
        0u32,
        "dialog-error",
        summary,
        body,
        Vec::<String>::new(),
        HashMap::<String, glib::Variant>::new(),
        -1i32,
    )
        .to_variant()
}

/// Show a notification, and return once the service has it. Does nothing
/// without a session bus or a notification service.
pub async fn send(summary: &str, body: &str) {
    let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
        return;
    };
    let _ = bus
        .call_future(
            Some(SERVICE),
            PATH,
            SERVICE,
            "Notify",
            Some(&parameters(summary, body)),
            None,
            gio::DBusCallFlags::NONE,
            TIMEOUT_MS,
        )
        .await;
}

/// [`send`] in the background, holding the application until it is done.
pub fn send_held(app: &gtk4::Application, summary: &str, body: &str) {
    let guard = app.hold();
    let (summary, body) = (summary.to_owned(), body.to_owned());
    glib::spawn_future_local(async move {
        send(&summary, &body).await;
        drop(guard);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_have_the_signature_of_notify_and_no_actions() {
        let parameters = parameters("Title", "Body");
        assert_eq!(parameters.type_().as_str(), "(susssasa{sv}i)");
        assert_eq!(parameters.child_value(3).str(), Some("Title"));
        assert_eq!(parameters.child_value(4).str(), Some("Body"));
        assert_eq!(parameters.child_value(5).n_children(), 0);
    }
}
