//! One warning that names every configured device not answering.
//!
//! A controller that is unplugged or has a new address leaves its device
//! registered but frozen, and the plugin keeps reading "active". The log says
//! so once and scrolls past. This keeps a single notice on the plugin page
//! that lists them, and clears it when the last one answers again.

use hc_types::PluginNotice;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::PluginNotices;

/// Tracks which configured devices are not answering, as one warning notice.
///
/// Call [`failed`](Self::failed) when a device does not answer and
/// [`answered`](Self::answered) when it does; both are cheap and safe to call
/// on every poll (an unchanged set sends nothing). `Clone` shares one set.
///
/// ```rust,ignore
/// let not_answering = NotAnswering::new(client.notices(), "WLED controller");
/// match client.get_state().await {
///     Ok(_) => not_answering.answered(&dev.hc_id),
///     Err(_) => not_answering.failed(&dev.hc_id, format!("{} ({})", dev.name, dev.host)),
/// }
/// ```
#[derive(Clone)]
pub struct NotAnswering {
    notices: PluginNotices,
    code: String,
    kind: String,
    remedy: String,
    /// Device id → how it is named in the notice.
    down: Arc<Mutex<BTreeMap<String, String>>>,
}

impl NotAnswering {
    /// `kind` is what one device is called in the message ("WLED controller",
    /// "Roku", "Sonos speaker"). The notice code is `devices_not_answering`.
    pub fn new(notices: PluginNotices, kind: impl Into<String>) -> Self {
        Self {
            notices,
            code: "devices_not_answering".into(),
            kind: kind.into(),
            remedy: "Check each one is powered and on the network. If its address changed, \
                     correct it in this plugin's configuration."
                .into(),
            down: Arc::default(),
        }
    }

    /// Replace the remedy shown with the notice.
    pub fn with_remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = remedy.into();
        self
    }

    /// `device_id` did not answer. `label` is how the notice names it, for
    /// example `"Kitchen (192.168.1.31)"`.
    pub fn failed(&self, device_id: &str, label: impl Into<String>) {
        let label = label.into();
        let changed = {
            let mut down = self.down.lock().unwrap();
            down.insert(device_id.to_string(), label.clone()) != Some(label)
        };
        if changed {
            self.publish();
        }
    }

    /// `device_id` answered (or was removed from the configuration).
    pub fn answered(&self, device_id: &str) {
        let changed = self.down.lock().unwrap().remove(device_id).is_some();
        if changed {
            self.publish();
        }
    }

    /// The labels of the devices not answering now, sorted by device id.
    pub fn current(&self) -> Vec<String> {
        self.down.lock().unwrap().values().cloned().collect()
    }

    fn publish(&self) {
        let labels = self.current();
        if labels.is_empty() {
            self.notices.clear(&self.code);
            return;
        }
        let message = match labels.as_slice() {
            [one] => format!("This {} is not answering: {one}.", self.kind),
            many => format!(
                "{} {}s are not answering: {}.",
                many.len(),
                self.kind,
                many.join(", ")
            ),
        };
        self.notices.raise(
            PluginNotice::warning(self.code.clone(), message).with_remedy(self.remedy.clone()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hc_types::NoticeLevel;

    #[test]
    fn lists_every_device_not_answering_and_clears_when_all_answer() {
        let notices = PluginNotices::test_instance();
        let t = NotAnswering::new(notices.clone(), "WLED controller");
        t.failed("wled_a", "Kitchen (10.0.0.1)");
        let cur = notices.current();
        assert_eq!(cur.len(), 1);
        assert_eq!(cur[0].code, "devices_not_answering");
        assert_eq!(cur[0].level, NoticeLevel::Warning);
        assert_eq!(
            cur[0].message,
            "This WLED controller is not answering: Kitchen (10.0.0.1)."
        );

        t.failed("wled_b", "Porch (10.0.0.2)");
        assert_eq!(
            notices.current()[0].message,
            "2 WLED controllers are not answering: Kitchen (10.0.0.1), Porch (10.0.0.2)."
        );

        t.answered("wled_a");
        assert_eq!(t.current(), vec!["Porch (10.0.0.2)".to_string()]);
        t.answered("never_failed");
        t.answered("wled_b");
        assert!(notices.current().is_empty());
    }
}
