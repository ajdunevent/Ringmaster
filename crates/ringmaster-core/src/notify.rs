//! Desktop notifications from the service, which has no GApplication of its own. They go the
//! way GIO would send them for the app: through the notification portal in a Flatpak, else
//! through `org.gtk.Notifications` with the app's ID, else `org.freedesktop.Notifications`. None
//! carries a default action, so clicking one opens Ringmaster as before.

use crate::settings::Alert;
use std::collections::HashMap;
use zbus::zvariant::Value;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const GTK: &str = "org.gtk.Notifications";
const FDO: &str = "org.freedesktop.Notifications";

pub struct Notifier {
    conn: zbus::Connection,
    /// IDs the freedesktop server gave each rule's last notification, so a newer one replaces it.
    replaces: HashMap<String, u32>,
}

impl Notifier {
    pub fn new(conn: zbus::Connection) -> Self {
        Self { conn, replaces: HashMap::new() }
    }

    pub async fn show(&mut self, alert: &Alert) {
        let id = format!("rule-{}", alert.rule_id);
        if let Err(e) = self.send(&id, alert).await {
            tracing::warn!(error = %e, "notification not shown");
        }
    }

    async fn send(&mut self, id: &str, alert: &Alert) -> zbus::Result<()> {
        let mut fields: HashMap<&str, Value> = HashMap::new();
        fields.insert("title", Value::from(alert.title.as_str()));
        fields.insert("body", Value::from(alert.body.as_str()));
        if crate::in_flatpak() {
            self.conn.call_method(Some(PORTAL), PORTAL_PATH, Some("org.freedesktop.portal.Notification"), "AddNotification", &(id, fields)).await?;
            return Ok(());
        }
        if self.has_owner(GTK).await {
            self.conn.call_method(Some(GTK), "/org/gtk/Notifications", Some(GTK), "AddNotification", &(crate::APP_ID, id, fields)).await?;
            return Ok(());
        }
        let mut hints: HashMap<&str, Value> = HashMap::new();
        hints.insert("desktop-entry", Value::from(crate::APP_ID));
        let replaces = self.replaces.get(id).copied().unwrap_or(0);
        let actions: Vec<&str> = Vec::new();
        let reply = self
            .conn
            .call_method(
                Some(FDO),
                "/org/freedesktop/Notifications",
                Some(FDO),
                "Notify",
                &("Ringmaster", replaces, crate::APP_ID, alert.title.as_str(), alert.body.as_str(), actions, hints, -1i32),
            )
            .await?;
        if let Ok(given) = reply.body().deserialize::<u32>() {
            self.replaces.insert(id.to_string(), given);
        }
        Ok(())
    }

    async fn has_owner(&self, name: &str) -> bool {
        let Ok(dbus) = zbus::fdo::DBusProxy::new(&self.conn).await else { return false };
        let Ok(name) = zbus::names::BusName::try_from(name) else { return false };
        dbus.name_has_owner(name).await.unwrap_or(false)
    }
}
