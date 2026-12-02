//! Customer messages (S2 L1): a stop's customer is told once that the trip is out, and once that the stop was delivered.
//! The words are the package's message templates, which a workspace edits; the send is the platform's (consent, opt-outs,
//! quiet hours and limits are enforced there), in the caller's transaction, so nothing goes unless the trip's change
//! commits. A stop is told once: the moment is kept on the stop, in the same commit, and the trip's row is locked by
//! the action that tells. The customer's address is the stop's contact, else the customer's own; with none, nobody is told.

use crate::status;
use chrono::{SecondsFormat, Utc};
use ferrum_domain::util::{elevated, id, rows, s};
use ferrum_kernel::messages::{self, Message, Recipient};
use ferrum_kernel::{Doc, Error, HookCtx, Result};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const OUT: &str = "logistics.out_for_delivery";
pub(crate) const DELIVERED: &str = "logistics.delivered";

/// Tells the customer of `stop` with `template`: the moment, or none when there is no one to tell or the workspace's
/// template cannot be sent (what is wrong with it shows in the platform's record of sends, not in a trip that cannot go).
pub(crate) async fn tell(hc: &mut HookCtx<'_>, trip: &Doc, stop: &Doc, template: &str) -> Result<Option<String>> {
    let clean = |v: Option<&str>| v.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let mut to = Recipient { email: clean(s(stop, "contact_email")), phone: clean(s(stop, "contact_phone")), ..Default::default() };
    if to.email.is_none()
        && to.phone.is_none()
        && let Some(customer) = id(stop, "customer")
    {
        let (email, phone): (Option<String>, Option<String>) = sqlx::query_as("select email, phone from e_customer where tenant_id = $1 and id = $2")
            .bind(hc.ctx.tenant)
            .bind(customer)
            .fetch_optional(&mut **hc.tx)
            .await?
            .unwrap_or_default();
        to.email = clean(email.as_deref());
        to.phone = clean(phone.as_deref());
    }
    if to.email.is_none() && to.phone.is_none() {
        return Ok(None);
    }
    let window = match (s(stop, "window_from"), s(stop, "window_to")) {
        (Some(a), Some(b)) => format!("{a}-{b}"),
        (Some(a), None) => format!("from {a}"),
        (None, Some(b)) => format!("by {b}"),
        (None, None) => String::new(),
    };
    // The arrival and the link to follow it are empty until Maps gives them (the connector): the templates print them only
    // when they are there.
    let values = json!({
        "address": s(stop, "address").unwrap_or_default(), "window": window,
        "eta": crate::maps::eta_window(hc.ctx, stop), "link": s(stop, "lmap_link").unwrap_or_default(),
    });
    let m = Message {
        template: template.into(),
        entity: Some("Trip".into()),
        record: id(trip, "id"),
        to: vec![to],
        values: values.as_object().cloned().unwrap_or_default(),
        ..Default::default()
    };
    match messages::send(hc.kernel, hc.tx, hc.ctx, &m).await {
        Ok(_) => Ok(Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true))),
        Err(Error::Validation(_) | Error::Invalid(_) | Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The trip has gone out: each stop still to be done is told once.
pub(crate) async fn out_for_delivery(hc: &mut HookCtx<'_>, trip: Uuid) -> Result<()> {
    let system = elevated(hc.ctx);
    let doc = hc.kernel.get_tx(&system, hc.tx, "Trip", trip, true).await?;
    let mut stops = rows(&doc, "stops");
    let mut changed = false;
    for r in stops.iter_mut() {
        if s(r, "told_out_at").is_some() || status(r, "Pending") != "Pending" {
            continue;
        }
        if let Some(at) = tell(hc, &doc, r, OUT).await? {
            r.insert("told_out_at".into(), json!(at));
            changed = true;
        }
    }
    if changed {
        let stops: Vec<Value> = stops.into_iter().map(Value::Object).collect();
        hc.kernel.update_tx(&system, hc.tx, "Trip", trip, crate::obj(json!({"stops": stops})), None).await?;
    }
    Ok(())
}
