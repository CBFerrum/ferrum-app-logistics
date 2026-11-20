//! A completed trip's cost in the books (logistics-4). Where the settings say so, the cost is posted as one submitted
//! journal entry in the trip's company: charged to its freight account, credited to the fleet costs applied account. ERP's declared operation makes the entry, in
//! this transaction, once per trip; Logistics keeps no accounts of its own. Fuel logs are not posted: the bill books fuel.

use async_trait::async_trait;
use chrono::NaiveDate;
use ferrum_domain::util::{d, id, money, rows, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub struct SettingsHook;

/// What came of posting a trip's cost.
pub(crate) enum Posted {
    Entry(Uuid, Option<String>),
    Skipped(&'static str),
}

/// A day typed as `YYYY-MM-DD`.
pub(crate) fn day(v: Option<&Value>) -> Option<NaiveDate> {
    v.and_then(Value::as_str).and_then(|v| NaiveDate::parse_from_str(v.get(..10).unwrap_or(v), "%Y-%m-%d").ok())
}

/// Posts the cost of `trip` (a completed trip, its row locked by the action) on `date`, or the trip's day.
pub(crate) async fn post(hc: &mut HookCtx<'_>, trip: &Doc, date: Option<NaiveDate>) -> Result<Posted> {
    let trip_id = id(trip, "id").ok_or_else(|| Error::internal("a trip without an id"))?;
    if id(trip, "cost_entry").is_some() {
        return Ok(Posted::Skipped("its cost is posted already"));
    }
    let cost = d(trip, "cost");
    if cost <= rust_decimal::Decimal::ZERO {
        return Ok(Posted::Skipped("it has no cost"));
    }
    let settings: Option<Uuid> =
        sqlx::query_scalar("select id from e_logistics_settings where tenant_id = $1 limit 1").bind(hc.ctx.tenant).fetch_optional(&mut **hc.tx).await?;
    let Some(settings) = settings else { return Ok(Posted::Skipped("posting trip costs is not switched on")) };
    let engine = sys(hc.ctx);
    let settings = hc.kernel.get_tx(&engine, hc.tx, "LogisticsSettings", settings, false).await?;
    if settings.get("post_trip_costs").and_then(Value::as_bool) != Some(true) {
        return Ok(Posted::Skipped("posting trip costs is not switched on"));
    }
    let Some(company) = id(trip, "company") else { return Ok(Posted::Skipped("the trip has no company")) };
    let Some(row) = rows(&settings, "cost_accounts").into_iter().find(|r| id(r, "company") == Some(company)) else {
        return Ok(Posted::Skipped("the settings have no accounts for its company"));
    };
    // An outside carrier's charge waits for its bill in the owed account; the fleet's own cost is applied against its expenses.
    let number = s(trip, "number").unwrap_or_default();
    let (credit, remark) = if s(trip, "carried_by") == Some("Carrier") {
        let owed = id(&row, "owed_account").ok_or_else(|| Error::invalid("no freight owed account for its company"))?;
        (owed, format!("Trip {number}: carried for us, carrier's reference {}", s(trip, "carrier_reference").unwrap_or("none")))
    } else {
        let applied = id(&row, "applied_account").ok_or_else(|| Error::invalid("no fleet costs applied account for its company"))?;
        (applied, format!("Trip {number}: {} km", s(trip, "distance_km").unwrap_or("0")))
    };
    let freight = id(&row, "freight_account").ok_or_else(|| Error::invalid("no freight account for its company"))?;
    let centre = row.get("cost_center").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
    let amount = money(cost);
    let on = date.or_else(|| day(trip.get("date"))).ok_or_else(|| Error::field("posting_date", "is a date"))?;
    let input = json!({
        "values": {
            "company": company.to_string(),
            "posting_date": on.to_string(),
            "remark": remark,
            "accounts": [
                {"account": freight.to_string(), "debit": amount, "credit": "0", "cost_center": centre},
                {"account": credit.to_string(), "debit": "0", "credit": amount, "cost_center": centre},
            ],
        },
        "submit": true,
    });
    // ERP's operation, in this transaction and once per trip: a refusal rolls its savepoint back and leaves no half entry.
    let receipt = hc
        .kernel
        .call_tx(
            &crate::keys::handle(hc.kernel)?,
            hc.ctx,
            hc.tx,
            &Invocation::new("accounting.journal_entry.create", input).key(format!("trip-cost:{trip_id}")),
        )
        .await?;
    let entry =
        receipt.result.get("id").and_then(Value::as_str).and_then(|v| v.parse().ok()).ok_or_else(|| Error::internal("ERP made an entry without its id"))?;
    Ok(Posted::Entry(entry, receipt.result.get("number").and_then(Value::as_str).map(str::to_string)))
}

#[async_trait]
impl DocHook for SettingsHook {
    fn name(&self) -> &'static str {
        "logistics.settings"
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut seen = HashSet::new();
        for r in rows(doc, "cost_accounts") {
            if let Some(c) = id(&r, "company")
                && !seen.insert(c)
            {
                return Err(Error::field("cost_accounts", "a company has one row"));
            }
        }
        Ok(())
    }
}
