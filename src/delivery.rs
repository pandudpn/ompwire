//! Where a scheduled run's report goes: one `Delivery` per gateway kind.
//!
//! A scheduled turn runs without a poller, so it cannot reuse a transport's [`Surface`]: it needs
//! the one thing that sends a finished report to a person. `schedule_run` resolves the gateway
//! stored on the schedule, asks this registry for its kind's `Delivery`, and hands over neutral
//! fields. Nothing here knows a platform; each kind's implementation lives with its transport.
//!
//! Port note: Python imported the two factories directly (`tg_surface.TelegramDelivery`,
//! `wa_outbox.WhatsAppDelivery`). Rust cannot: those modules are written by other agents and would
//! make this file depend on the transport layer. The registry is therefore explicit — a transport
//! installs its factory at startup:
//!
//! ```ignore
//! delivery::register("telegram", |gateway| {
//!     Ok(Box::new(TelegramDelivery::new(gateways::token(gateway))))
//! });
//! ```
//!
//! `schedule_run` (the process a timer starts) must let the transports install their factories
//! before it calls [`for_gateway`]:
//!
//! ```ignore
//! tg_surface::register_delivery();
//! wa_outbox::register_delivery();
//! ```
//!
//! Each of those is one `delivery::register(kind, factory)` call in the transport module. Until a
//! kind is registered, `for_gateway` refuses it with the same message Python gave for a kind it had
//! no delivery for.
//!
//! [`Surface`]: crate::engine::Surface

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use async_trait::async_trait;

use crate::attachments::Outgoing;
use crate::gateways::{Gateway, GatewayError};

/// One finished scheduled run's report, in platform-neutral fields.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub title: String,
    /// the schedule's calendar expression and timezone, e.g. "every day at 07:00 · Asia/Jakarta"
    pub when: String,
    pub ok: bool,
    /// the word the card shows: "done", "agent failed", …
    pub word: String,
    pub rows: Vec<(String, String)>,
    pub body_markdown: String,
    /// a failure carries the reason, not a half answer: the card is read hours later
    pub error: String,
    pub footer: String,
    pub files: Vec<Outgoing>,
    pub rejected: Vec<String>,
}

/// One finished scheduled run, sent to `target` (the destination within that gateway).
#[async_trait]
pub trait Delivery: Send + Sync {
    /// Send the report; returns how many messages went out.
    async fn deliver(&self, target: &str, report: &Report) -> anyhow::Result<usize>;
}

/// Builds the delivery for one gateway kind. A transport installs one at startup.
pub type Factory = fn(&Gateway) -> anyhow::Result<Box<dyn Delivery>>;

static FACTORIES: LazyLock<Mutex<BTreeMap<String, Factory>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Install (or replace) the delivery factory for one gateway kind.
pub fn register(kind: &str, factory: Factory) {
    FACTORIES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(kind.to_string(), factory);
}

/// Every kind a delivery is registered for, sorted.
pub fn registered() -> Vec<String> {
    FACTORIES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .keys()
        .cloned()
        .collect()
}

/// The delivery for this gateway's kind.
pub fn for_gateway(gateway: &Gateway) -> Result<Box<dyn Delivery>, GatewayError> {
    let factory = FACTORIES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&gateway.kind)
        .copied();
    let Some(factory) = factory else {
        let have = registered();
        return Err(GatewayError(format!(
            "gateway '{}' is a {} bot, and no delivery exists for that kind (have: {})",
            gateway.name,
            gateway.kind,
            have.join(", ")
        )));
    };
    factory(gateway).map_err(|exc| GatewayError(exc.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo(std::sync::Arc<Mutex<Vec<String>>>);

    #[async_trait]
    impl Delivery for Echo {
        async fn deliver(&self, target: &str, report: &Report) -> anyhow::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(format!("{target}:{}", report.title));
            Ok(1)
        }
    }

    fn telegram(gateway: &Gateway) -> anyhow::Result<Box<dyn Delivery>> {
        let _ = gateway;
        Ok(Box::new(Echo(std::sync::Arc::new(Mutex::new(Vec::new())))))
    }

    fn gateway(kind: &str) -> Gateway {
        let mut gateway = Gateway::new("tg");
        gateway.kind = kind.to_string();
        gateway
    }

    #[test]
    fn a_kind_without_a_factory_names_what_it_has() {
        let err = match for_gateway(&gateway("carrier-pigeon")) {
            Ok(_) => panic!("an unknown kind must be refused"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("no delivery exists for that kind"),
            "{err}"
        );
        assert!(err.to_string().contains("carrier-pigeon"), "{err}");
    }

    #[test]
    fn a_registered_kind_builds_its_delivery() {
        register("pigeon-test", telegram);
        assert!(registered().contains(&"pigeon-test".to_string()));
        assert!(for_gateway(&gateway("pigeon-test")).is_ok());
    }

    #[test]
    fn a_report_carries_every_field_python_passed_by_keyword() {
        let report = Report {
            title: "morning".into(),
            when: "every day at 07:00 · Asia/Jakarta".into(),
            ok: false,
            word: "agent failed".into(),
            rows: vec![("took".into(), "0.4s".into())],
            body_markdown: String::new(),
            error: "ACP command not found: omp".into(),
            footer: "07:00:04 WIB · 0.4s · morning".into(),
            files: vec![Outgoing {
                path: std::path::PathBuf::from("/tmp/out.csv"),
                size: 12,
            }],
            rejected: vec!["/etc/shadow: outside the working directory".into()],
        };
        assert!(!report.ok && report.rows.len() == 1 && report.files.len() == 1);
    }
}
