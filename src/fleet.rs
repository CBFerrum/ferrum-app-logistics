//! The fleet's upkeep and running costs. A fuel log's litres are more than none and its cost none
//! or more; its odometer reading is never below one logged on that day or before, nor above one
//! logged after, and it moves the vehicle's reading on, never back. A vehicle's service is due by
//! the day (its next service on or before the workspace's day) or by the kilometres (its reading
//! at its last service and every so many km since); "It Was Serviced" records the reading and the
//! next service's day. Upkeep marks the services falling due by the day. Fleet Costs gives each
//! vehicle's completed trips, their distance and cost, and its fuel over a range of days.

use crate::obj;
use async_trait::async_trait;
use chrono::{Datelike, NaiveDate};
use ferrum_domain::reports::{Params, ReportSource, col, read_tx};
use ferrum_domain::util::{d, elevated, id, money};
use ferrum_kernel::{Ctx, Doc, DocHook, Error, HookCtx, Kernel, Result};
use ferrum_meta::effective::Schema;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

pub struct VehicleHook;
pub struct FuelHook;
pub struct ServiceHook;
pub struct FleetReports;

/// Whether a vehicle's service is due: by the day, or by the kilometres since the last one.
pub(crate) fn due(odometer: Option<i64>, last: Option<i64>, every: Option<i64>, next_on: Option<NaiveDate>, today: NaiveDate) -> bool {
    let by_day = next_on.is_some_and(|on| on <= today);
    let by_km = matches!((odometer, every), (Some(km), Some(n)) if n > 0 && km >= last.unwrap_or(0) + n);
    by_day || by_km
}

/// A whole number, as a record or a form gives it.
fn int(v: Option<&Value>) -> Option<i64> {
    v.and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
}

/// A day, when there is one.
fn day(v: Option<&Value>) -> Option<NaiveDate> {
    v.and_then(Value::as_str).and_then(|v| NaiveDate::parse_from_str(v.get(..10).unwrap_or(v), "%Y-%m-%d").ok())
}

#[async_trait]
impl DocHook for VehicleHook {
    fn name(&self) -> &'static str {
        "logistics.vehicle"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["service_due"]
    }

    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let km = |k: &str| int(doc.get(k));
        let due = due(km("odometer_km"), km("last_service_km"), km("service_every_km"), day(doc.get("next_service_on")), hc.ctx.today());
        doc.insert("service_due".into(), json!(due));
        Ok(())
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        for k in ["odometer_km", "last_service_km", "service_every_km"] {
            if int(doc.get(k)).is_some_and(|v| v < 0) {
                return Err(Error::field(k, "is zero or more"));
            }
        }
        if d(doc, "cost_per_km") < Decimal::ZERO {
            return Err(Error::field("cost_per_km", "is zero or more"));
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "serviced" {
            return Ok(None);
        }
        let vehicle = id(doc, "id").ok_or_else(|| Error::internal("a vehicle without an id"))?;
        let km = int(params.get("odometer_km")).ok_or_else(|| Error::field("odometer_km", "is required"))?;
        let reading = int(doc.get("odometer_km")).unwrap_or(0);
        if km < reading {
            return Err(Error::field("odometer_km", format!("the odometer reads {reading} km already")));
        }
        let next = day(params.get("next_service_on"));
        if next.is_some_and(|n| n <= hc.ctx.today()) {
            return Err(Error::field("next_service_on", "the next service is after today"));
        }
        let cost = match params.get("cost").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.as_f64().map(|f| f.to_string()))
                    .and_then(|c| c.trim().parse::<Decimal>().ok())
                    .filter(|c| *c >= Decimal::ZERO)
                    .ok_or_else(|| Error::field("cost", "is zero or more"))?,
            ),
        };
        // The history and the vehicle's readings change together: this transaction is both, and the action holds the vehicle's row.
        let by = if hc.ctx.email.is_empty() { hc.ctx.user.to_string() } else { hc.ctx.email.clone() };
        let service = hc
            .kernel
            .insert_tx(
                &elevated(hc.ctx),
                hc.tx,
                "VehicleService",
                obj(json!({"vehicle": vehicle, "date": hc.ctx.today(), "kind": "Service", "odometer_km": km, "work_done": params.get("work_done").filter(|v| !v.is_null()),
                           "cost": cost.map(money), "supplier": params.get("supplier").filter(|v| !v.is_null()), "recorded_by": by})),
            )
            .await?;
        let saved = hc
            .kernel
            .update_tx(&elevated(hc.ctx), hc.tx, "Vehicle", vehicle, obj(json!({"odometer_km": km, "last_service_km": km, "next_service_on": next})), None)
            .await?;
        Ok(Some(json!({"service_due": saved.get("service_due"), "service": service.get("id")})))
    }
}

#[async_trait]
impl DocHook for ServiceHook {
    fn name(&self) -> &'static str {
        "logistics.service"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["recorded_by"]
    }

    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        if doc.get("recorded_by").is_none_or(Value::is_null) {
            doc.insert("recorded_by".into(), json!(if hc.ctx.email.is_empty() { hc.ctx.user.to_string() } else { hc.ctx.email.clone() }));
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if day(doc.get("date")).is_some_and(|on| on > hc.ctx.today()) {
            return Err(Error::field("date", "is not after today"));
        }
        Ok(())
    }

    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if hc.ctx.is_system {
            return Ok(());
        }
        match old {
            None if doc.get("kind").and_then(Value::as_str) == Some("Service") => {
                Err(Error::field("kind", "a service is recorded with It Was Serviced on the vehicle"))
            }
            Some(o) if o.get("vehicle") != doc.get("vehicle") || o.get("kind") != doc.get("kind") => {
                Err(Error::invalid("a history row keeps its vehicle and its kind"))
            }
            _ => Ok(()),
        }
    }
}

#[async_trait]
impl DocHook for FuelHook {
    fn name(&self) -> &'static str {
        "logistics.fuel"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["vehicle", "source"]
    }

    /// A card statement's line names a card, not a vehicle: the vehicle holding the card is the one. A line with the
    /// statement's own reference is a card line; a log typed by hand is as it was.
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let trimmed = |doc: &Doc, k: &str| doc.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
        let (card, reference) = (trimmed(doc, "fuel_card"), trimmed(doc, "external_ref"));
        doc.insert("fuel_card".into(), json!(card));
        doc.insert("external_ref".into(), json!(reference));
        doc.insert("source".into(), json!(if reference.is_some() { "Fuel Card" } else { "Entered" }));
        let Some(card) = card else { return Ok(()) };
        match id(doc, "vehicle") {
            None => {
                let found: Option<Uuid> = sqlx::query_scalar("select id from e_vehicle where tenant_id = $1 and fuel_card = $2")
                    .bind(hc.ctx.tenant)
                    .bind(&card)
                    .fetch_optional(&mut **hc.tx)
                    .await?;
                let vehicle = found.ok_or_else(|| Error::field("fuel_card", "no vehicle holds this card"))?;
                doc.insert("vehicle".into(), json!(vehicle.to_string()));
            }
            Some(vehicle) => {
                let held: Option<String> = sqlx::query_scalar("select fuel_card from e_vehicle where tenant_id = $1 and id = $2")
                    .bind(hc.ctx.tenant)
                    .bind(vehicle)
                    .fetch_optional(&mut **hc.tx)
                    .await?
                    .flatten();
                if held.as_deref() != Some(card.as_str()) {
                    return Err(Error::field("fuel_card", "is not this vehicle's card"));
                }
            }
        }
        Ok(())
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if d(doc, "litres") <= Decimal::ZERO {
            return Err(Error::field("litres", "is more than none"));
        }
        if d(doc, "cost") < Decimal::ZERO {
            return Err(Error::field("cost", "is zero or more"));
        }
        if int(doc.get("odometer_km")).is_some_and(|v| v < 0) {
            return Err(Error::field("odometer_km", "is zero or more"));
        }
        Ok(())
    }

    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        // A line from a card statement is kept as it came: only its note and driver are changed by a person.
        if let Some(o) = old.filter(|o| o.get("external_ref").is_some_and(|v| !v.is_null()))
            && !hc.ctx.is_system
        {
            let same = |k: &str| match (o.get(k), doc.get(k)) {
                (Some(a), Some(b)) if a == b => true,
                (Some(a), Some(b)) => {
                    matches!((a.as_str().and_then(|v| v.parse::<Decimal>().ok()), b.as_str().and_then(|v| v.parse::<Decimal>().ok())), (Some(x), Some(y)) if x == y)
                }
                (a, b) => a.is_none_or(Value::is_null) && b.is_none_or(Value::is_null),
            };
            if !["external_ref", "fuel_card", "vehicle", "litres", "cost"].into_iter().all(same) {
                return Err(Error::invalid("a line from a card statement is kept as it came"));
            }
        }
        let (Some(vehicle), Some(km), Some(on)) = (id(doc, "vehicle"), int(doc.get("odometer_km")), day(doc.get("date"))) else { return Ok(()) };
        // The odometer never goes back: not below a reading on that day or before, nor above a later one.
        let (before, after): (Option<i64>, Option<i64>) = sqlx::query_as(
            "select max(odometer_km) filter (where \"date\" <= $3), min(odometer_km) filter (where \"date\" > $3) \
             from e_fuel_log where tenant_id = $1 and vehicle = $2 and id <> $4",
        )
        .bind(hc.ctx.tenant)
        .bind(vehicle)
        .bind(on)
        .bind(id(doc, "id").unwrap_or_else(Uuid::nil))
        .fetch_one(&mut **hc.tx)
        .await?;
        if let Some(b) = before.filter(|b| km < *b) {
            return Err(Error::field("odometer_km", format!("the odometer read {b} km by that day already: it never goes back")));
        }
        if let Some(a) = after.filter(|a| km > *a) {
            return Err(Error::field("odometer_km", format!("a later fuel log reads {a} km: the odometer never goes back")));
        }
        Ok(())
    }

    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, _old: Option<&Doc>) -> Result<()> {
        let (Some(vehicle), Some(km)) = (id(doc, "vehicle"), int(doc.get("odometer_km"))) else { return Ok(()) };
        let reading: Option<i64> = sqlx::query_scalar("select odometer_km from e_vehicle where tenant_id = $1 and id = $2")
            .bind(hc.ctx.tenant)
            .bind(vehicle)
            .fetch_optional(&mut **hc.tx)
            .await?
            .flatten();
        // Moved on, through the vehicle's own save, so its service falls due by the kilometres.
        if reading.is_none_or(|r| km > r) {
            hc.kernel.update_tx(&elevated(hc.ctx), hc.tx, "Vehicle", vehicle, obj(json!({"odometer_km": km})), None).await?;
        }
        Ok(())
    }
}

/// Marks the services falling due by `today` in one workspace.
pub(crate) async fn upkeep(k: &Kernel, tenant: Uuid, schema: Arc<Schema>, today: NaiveDate) -> Result<()> {
    let ctx = Ctx::system(tenant, schema);
    let mut tx = k.db.tenant_tx(tenant).await?;
    let falling: Vec<Uuid> =
        sqlx::query_scalar("select id from e_vehicle where tenant_id = $1 and next_service_on <= $2 and not coalesce(service_due, false) order by id")
            .bind(tenant)
            .bind(today)
            .fetch_all(&mut *tx)
            .await?;
    for v in falling {
        k.set_values_tx(&ctx, &mut tx, "Vehicle", v, obj(json!({"service_due": true}))).await?;
    }
    tx.commit().await?;
    Ok(())
}

#[async_trait]
impl ReportSource for FleetReports {
    fn catalog(&self) -> Vec<Value> {
        vec![json!({"name": "logistics_fleet_costs", "label": "Fleet Costs", "module": "logistics", "entity": "Vehicle", "scoped": false,
                    "params": [{"name": "from_date", "label": "From Date", "type": "date"}, {"name": "to_date", "label": "To Date", "type": "date"},
                               {"name": "vehicle", "label": "Vehicle", "type": "link", "to": "Vehicle"}]})]
    }

    async fn run(&self, k: &Kernel, ctx: &Ctx, name: &str, params: &HashMap<String, String>) -> Result<Value> {
        if name != "logistics_fleet_costs" {
            return Err(Error::NotFound(format!("report {name}")));
        }
        // The report is every vehicle's cost: a dispatcher's, as recording a proof is (src/pod.rs).
        if !(ctx.is_admin || ctx.is_system || ctx.roles.iter().any(|r| r == "Fleet Dispatcher")) {
            return Err(Error::Forbidden("Fleet Costs is a Fleet Dispatcher's report".into()));
        }
        let p = Params { raw: params };
        let to = p.date("to_date")?.unwrap_or_else(|| ctx.today());
        let from = p.date("from_date")?.unwrap_or_else(|| to.with_day(1).unwrap_or(to));
        if from > to {
            return Err(Error::field("from_date", "must not be after the to date"));
        }
        let vehicle = p.uuid("vehicle")?;
        let mut tx = read_tx(k, ctx).await?;
        let found: Vec<(String, i64, Decimal, Decimal, Decimal, Decimal, Option<i64>, Decimal)> = sqlx::query_as(
            "select v.registration, t.trips, t.km, t.cost, f.litres, f.cost, f.driven, sv.cost from e_vehicle v \
             cross join lateral (select count(*) trips, coalesce(sum(distance_km), 0) km, coalesce(sum(cost), 0) cost from e_trip \
                 where tenant_id = v.tenant_id and vehicle = v.id and status = 'Completed' and \"date\" between $2 and $3) t \
             cross join lateral (select coalesce(sum(litres), 0) litres, coalesce(sum(cost), 0) cost, max(odometer_km) - min(odometer_km) driven \
                 from e_fuel_log where tenant_id = v.tenant_id and vehicle = v.id and \"date\" between $2 and $3) f \
             cross join lateral (select coalesce(sum(cost), 0) cost from e_vehicle_service \
                 where tenant_id = v.tenant_id and vehicle = v.id and \"date\" between $2 and $3) sv \
             where v.tenant_id = $1 and ($4::uuid is null or v.id = $4) order by v.registration",
        )
        .bind(ctx.tenant)
        .bind(from)
        .bind(to)
        .bind(vehicle)
        .fetch_all(&mut *tx)
        .await?;
        tx.rollback().await?;
        let rows: Vec<Value> = found
            .into_iter()
            .map(|(registration, trips, km, trip_cost, litres, fuel_cost, driven, service_cost)| {
                // Litres per 100 km by the odometer, once two readings span the range.
                let per_100 = driven.filter(|n| *n > 0).map(|n| money((litres * Decimal::from(100) / Decimal::from(n)).round_dp(2)));
                json!({"vehicle": registration, "trips": trips, "distance_km": money(km), "trip_cost": money(trip_cost), "litres": money(litres),
                       "fuel_cost": money(fuel_cost), "service_cost": money(service_cost), "driven_km": driven, "litres_per_100km": per_100})
            })
            .collect();
        Ok(json!({
            "columns": [col("vehicle", "Vehicle", "data"), col("trips", "Completed Trips", "int"), col("distance_km", "Distance (km, straight line)", "decimal"),
                col("trip_cost", "Trip Cost", "currency"), col("litres", "Litres", "decimal"), col("fuel_cost", "Fuel Cost", "currency"), col("service_cost", "Service Cost", "currency"),
                col("driven_km", "Driven (km, odometer)", "int"), col("litres_per_100km", "Litres per 100 km", "decimal")],
            "rows": rows,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::due;
    use chrono::NaiveDate;

    #[test]
    fn a_service_falls_due_by_the_day_or_the_kilometres() {
        let today = NaiveDate::from_ymd_opt(2026, 11, 6).unwrap();
        let (yesterday, tomorrow) = (today.pred_opt(), today.succ_opt());
        assert!(!due(Some(14_999), Some(5_000), Some(10_000), tomorrow, today));
        assert!(due(Some(15_000), Some(5_000), Some(10_000), tomorrow, today));
        assert!(due(Some(100), None, None, Some(today), today) && due(Some(100), None, None, yesterday, today));
        assert!(!due(Some(9_999), None, Some(10_000), None, today) && due(Some(10_000), None, Some(10_000), None, today));
        assert!(!due(None, None, Some(10_000), None, today) && !due(Some(50_000), Some(0), Some(0), None, today));
    }
}
