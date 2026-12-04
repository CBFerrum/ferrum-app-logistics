//! Trips. A trip's stops are numbered in the order they are visited, its load is their weight
//! (collections' too; a stop with no weight typed takes its goods', each line at its item's weight), and its distance is the straight line from the depot through them and back
//! when every one has its place. A stop is a delivery, of a submitted delivery note, or a
//! collection, of a return delivery note in draft that is submitted once the goods are collected;
//! either may have a window (HH:MM to HH:MM). Ordering the stops visits them by when their windows
//! open, nearest first among those opening together. Dispatching wants a vehicle on the road that carries the load, a
//! driver active and licensed on the day, neither out on another trip at the time (a vehicle may
//! go out again once its trip is completed), and each note on no other open trip; the delivery
//! notes then carry the vehicle. A dispatched trip keeps its stops; it completes once each is
//! delivered, collected or failed, its cost then its distance at the vehicle's cost per km.

use crate::geo::{Point, nearest_first, round_trip};
use crate::{obj, status};
use async_trait::async_trait;
use chrono::Utc;
use ferrum_domain::util::{d, elevated, id, money, rows, s};
use ferrum_kernel::{Doc, DocHook, Error, HookCtx, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub struct TripHook;

/// A record's place, when it has both its latitude and its longitude.
pub(crate) fn place(doc: &Doc) -> Option<Point> {
    let (la, lo) = (doc.get("latitude").filter(|v| !v.is_null())?, doc.get("longitude").filter(|v| !v.is_null())?);
    let num = |v: &Value| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64());
    Some((num(la)?, num(lo)?))
}

/// A time of day as `HH:MM`, or why it is not one.
pub(crate) fn clock(v: &str) -> Option<String> {
    chrono::NaiveTime::parse_from_str(v.trim(), "%H:%M").ok().map(|t| t.format("%H:%M").to_string())
}

/// Stops visited by when their windows open (one without a window opens at the start of the day),
/// nearest first among those opening together: `nearest` is the order nearest first.
/// ponytail: a sort, not a route weighing windows against driving time; that is a solver's job
/// (VROOM, say) once road times come from a maps provider (BLOCK-MAPS-KEY).
pub(crate) fn by_windows(nearest: Vec<usize>, opens: &[Option<String>]) -> Vec<usize> {
    let mut order = nearest;
    order.sort_by_key(|i| opens.get(*i).cloned().flatten().unwrap_or_else(|| "00:00".into()));
    order
}

/// What a trip visits: each stop's kind, customer, notes, address and weight, in order. A window
/// may move once the trip is out.
fn route(doc: &Doc) -> Vec<(Vec<Option<String>>, Decimal)> {
    const WHAT: [&str; 5] = ["kind", "customer", "delivery_note", "return_note", "address"];
    rows(doc, "stops").iter().map(|r| (WHAT.iter().map(|k| s(r, k).map(str::to_string)).collect(), d(r, "weight_kg"))).collect()
}

#[async_trait]
impl DocHook for TripHook {
    fn name(&self) -> &'static str {
        "logistics.trip"
    }

    fn fills(&self) -> &'static [&'static str] {
        &["stops", "total_weight", "weight_unknown", "total_volume_m3", "total_pallets", "distance_km"]
    }

    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let mut stops = rows(doc, "stops");
        for (i, r) in stops.iter_mut().enumerate() {
            r.insert("sequence".into(), json!(i + 1));
        }
        // A stop with no weight typed takes its goods': each line's quantity at its item's Weight
        // (kg), Logistics' field on Item. One typed stays as typed. Goods whose item has no weight
        // are not taken as weighing nothing: the stop's weight is unknown, and says which (FEO-008).
        for r in stops.iter_mut() {
            r.insert("weight_unknown".into(), json!(false));
            r.insert("unweighed".into(), Value::Null);
        }
        for r in stops.iter_mut().filter(|r| d(r, "weight_kg") <= Decimal::ZERO) {
            let Some(note) = id(r, "delivery_note").or_else(|| id(r, "return_note")) else { continue };
            let (goods, missing): (Option<Decimal>, Option<String>) = sqlx::query_as(
                "select sum(abs(coalesce(i.stock_qty, i.qty)) * coalesce((it.ext->>'logistics_weight_kg')::numeric, 0)), \
                        string_agg(distinct it.item_name, ', ') filter (where coalesce((it.ext->>'logistics_weight_kg')::numeric, 0) <= 0) \
                 from e_delivery_note__items i join e_item it on it.tenant_id = i.tenant_id and it.id = i.item \
                 where i.tenant_id = $1 and i.parent_id = $2",
            )
            .bind(hc.ctx.tenant)
            .bind(note)
            .fetch_one(&mut **hc.tx)
            .await?;
            match missing {
                Some(names) => {
                    r.insert("weight_unknown".into(), json!(true));
                    r.insert("unweighed".into(), json!(names.chars().take(500).collect::<String>()));
                }
                None => {
                    if let Some(kg) = goods.filter(|kg| *kg > Decimal::ZERO) {
                        r.insert("weight_kg".into(), money(kg));
                    }
                }
            }
        }
        // The same for volume and pallets (S6 L1): a stop with none typed takes its goods' from their items, unknown is not
        // nothing, and each line takes the pallets it fills, rounded up (lines never share a pallet).
        let whole = |r: &Doc, k: &str| r.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(0);
        for r in stops.iter_mut() {
            r.insert("volume_unknown".into(), json!(false));
            r.insert("unmeasured".into(), Value::Null);
        }
        for r in stops.iter_mut() {
            let (needs_volume, needs_pallets) = (d(r, "volume_m3") <= Decimal::ZERO, whole(r, "pallets") <= 0);
            let Some(note) = id(r, "delivery_note").or_else(|| id(r, "return_note")).filter(|_| needs_volume || needs_pallets) else { continue };
            let (volume, missing, pallets): (Option<Decimal>, Option<String>, Option<Decimal>) = sqlx::query_as(
                "select sum(abs(coalesce(i.stock_qty, i.qty)) * coalesce((it.ext->>'logistics_volume_m3')::numeric, 0)), \
                        string_agg(distinct it.item_name, ', ') filter (where coalesce((it.ext->>'logistics_volume_m3')::numeric, 0) <= 0), \
                        sum(case when coalesce((it.ext->>'logistics_per_pallet')::numeric, 0) > 0 \
                                 then ceil(abs(coalesce(i.stock_qty, i.qty)) / (it.ext->>'logistics_per_pallet')::numeric) else 0 end) \
                 from e_delivery_note__items i join e_item it on it.tenant_id = i.tenant_id and it.id = i.item \
                 where i.tenant_id = $1 and i.parent_id = $2",
            )
            .bind(hc.ctx.tenant)
            .bind(note)
            .fetch_one(&mut **hc.tx)
            .await?;
            if needs_volume {
                match missing {
                    Some(names) => {
                        r.insert("volume_unknown".into(), json!(true));
                        r.insert("unmeasured".into(), json!(names.chars().take(500).collect::<String>()));
                    }
                    None => {
                        if let Some(m3) = volume.filter(|m3| *m3 > Decimal::ZERO) {
                            r.insert("volume_m3".into(), money(m3));
                        }
                    }
                }
            }
            if needs_pallets && let Some(n) = pallets.and_then(|p| p.to_i64()).filter(|n| *n > 0) {
                r.insert("pallets".into(), json!(n));
            }
        }
        let volume: Decimal = stops.iter().map(|r| d(r, "volume_m3")).sum();
        let pallets: i64 = stops.iter().map(|r| whole(r, "pallets")).sum();
        doc.insert("total_volume_m3".into(), money(volume));
        doc.insert("total_pallets".into(), json!(pallets));
        let unknown = stops.iter().any(|r| r.get("weight_unknown") == Some(&json!(true)));
        let load: Decimal = stops.iter().map(|r| d(r, "weight_kg")).sum();
        let depot = match id(doc, "depot") {
            Some(dp) => sqlx::query_as::<_, (Option<Decimal>, Option<Decimal>)>("select latitude, longitude from e_depot where tenant_id = $1 and id = $2")
                .bind(hc.ctx.tenant)
                .bind(dp)
                .fetch_optional(&mut **hc.tx)
                .await?
                .and_then(|(a, b)| Some((a?.to_f64()?, b?.to_f64()?))),
            None => None,
        };
        let places: Option<Vec<Point>> = stops.iter().map(place).collect();
        let distance = match (depot, places) {
            (Some(start), Some(p)) if !p.is_empty() => json!(format!("{:.1}", round_trip(start, &p))),
            _ => Value::Null,
        };
        doc.insert("stops".into(), Value::Array(stops.into_iter().map(Value::Object).collect()));
        doc.insert("total_weight".into(), money(load));
        doc.insert("weight_unknown".into(), json!(unknown));
        doc.insert("distance_km".into(), distance);
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if matches!(status(doc, "Planned"), "Completed" | "Cancelled") {
            return Ok(());
        }
        let stops = rows(doc, "stops");
        if stops.iter().any(|r| d(r, "weight_kg") < Decimal::ZERO) {
            return Err(Error::field("stops", "a stop's weight is zero or more"));
        }
        for (i, r) in stops.iter().enumerate() {
            let n = i + 1;
            let window = |k: &str| match s(r, k).map(str::trim).filter(|v| !v.is_empty()) {
                None => Ok(None),
                Some(v) => clock(v).map(Some).ok_or_else(|| Error::field("stops", format!("stop {n}'s window is a time like 09:30, not {v}"))),
            };
            if let (Some(from), Some(to)) = (window("window_from")?, window("window_to")?)
                && to < from
            {
                return Err(Error::field("stops", format!("stop {n}'s window closes before it opens")));
            }
            let collection = s(r, "kind") == Some("Collection");
            if collection && id(r, "delivery_note").is_some() {
                return Err(Error::field("stops", format!("stop {n} collects: its goods come with a return note, not a delivery note")));
            }
            if !collection && id(r, "return_note").is_some() {
                return Err(Error::field("stops", format!("stop {n} delivers: a return note goes with a collection")));
            }
            if let Some(back) = id(r, "return_note") {
                // Locked, as a delivery note is below, before its other trips are looked for.
                let row: Option<(i16, bool, Option<String>)> = sqlx::query_as(
                    "select docstatus, coalesce(is_return, false), number from e_delivery_note where tenant_id = $1 and id = $2 for no key update",
                )
                .bind(hc.ctx.tenant)
                .bind(back)
                .fetch_optional(&mut **hc.tx)
                .await?;
                let (docstatus, is_return, _) = row.ok_or_else(|| Error::field("stops", "a return note there is not this workspace's"))?;
                if !is_return || (docstatus != 0 && status(doc, "Planned") == "Planned") {
                    return Err(Error::field(
                        "stops",
                        format!("stop {n}'s return note is a return delivery note in draft, submitted when the goods are collected"),
                    ));
                }
            }
        }
        let mut notes = HashSet::new();
        for r in &stops {
            let Some(note) = id(r, "delivery_note") else { continue };
            if !notes.insert(note) {
                return Err(Error::field("stops", "a delivery note is one stop of a trip"));
            }
            // The note locked before its other trips are looked for: trips saved with it at the same
            // moment take turns, and each sees the one before. An exclusion constraint cannot hold
            // it: the note is on a stop, and whether its trip is open is the trip's.
            let row: Option<(i16, Option<String>)> =
                sqlx::query_as("select docstatus, number from e_delivery_note where tenant_id = $1 and id = $2 for no key update")
                    .bind(hc.ctx.tenant)
                    .bind(note)
                    .fetch_optional(&mut **hc.tx)
                    .await?;
            let (docstatus, number) = row.ok_or_else(|| Error::field("stops", "a delivery note there is not this workspace's"))?;
            let number = number.unwrap_or_default();
            if docstatus != 1 {
                return Err(Error::field("stops", format!("delivery note {number} is not submitted: the goods have not left the books")));
            }
            let other: Option<String> = sqlx::query_scalar(
                "select t.number from e_trip t join e_trip__stops st on st.tenant_id = t.tenant_id and st.parent_id = t.id \
                 where t.tenant_id = $1 and st.delivery_note = $2 and t.id <> $3 and t.status in ('Planned', 'Dispatched') limit 1",
            )
            .bind(hc.ctx.tenant)
            .bind(note)
            .bind(id(doc, "id").unwrap_or_else(Uuid::nil))
            .fetch_optional(&mut **hc.tx)
            .await?;
            if let Some(trip) = other {
                return Err(Error::field("stops", format!("delivery note {number} is on {trip} already")));
            }
        }
        for r in &stops {
            let Some(back) = id(r, "return_note") else { continue };
            if !notes.insert(back) {
                return Err(Error::field("stops", "a return note is one stop of a trip"));
            }
            let other: Option<String> = sqlx::query_scalar(
                "select t.number from e_trip t join e_trip__stops st on st.tenant_id = t.tenant_id and st.parent_id = t.id \
                 where t.tenant_id = $1 and st.return_note = $2 and t.id <> $3 and t.status in ('Planned', 'Dispatched') limit 1",
            )
            .bind(hc.ctx.tenant)
            .bind(back)
            .bind(id(doc, "id").unwrap_or_else(Uuid::nil))
            .fetch_optional(&mut **hc.tx)
            .await?;
            if let Some(trip) = other {
                return Err(Error::field("stops", format!("that return note is collected on {trip} already")));
            }
        }
        Ok(())
    }

    async fn validate_change(&self, hc: &mut HookCtx<'_>, old: Option<&Doc>, doc: &Doc) -> Result<()> {
        if hc.ctx.is_system {
            return Ok(());
        }
        let Some(o) = old else { return Ok(()) };
        match status(o, "Planned") {
            "Planned" => Ok(()),
            "Dispatched"
                if route(o) == route(doc)
                    && s(o, "vehicle") == s(doc, "vehicle")
                    && s(o, "driver") == s(doc, "driver")
                    && s(o, "date") == s(doc, "date")
                    && s(o, "carried_by") == s(doc, "carried_by")
                    && s(o, "carrier") == s(doc, "carrier") =>
            {
                Ok(())
            }
            "Dispatched" => Err(Error::invalid("a dispatched trip keeps its vehicle, driver and stops: cancel it and plan another")),
            st => Err(Error::invalid(format!("a {} trip is not changed", st.to_lowercase()))),
        }
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        let trip = id(doc, "id").ok_or_else(|| Error::internal("a trip without an id"))?;
        let system = elevated(hc.ctx);
        let now = Utc::now().to_rfc3339();
        match name {
            "plan_route" => {
                let depot = id(doc, "depot").ok_or_else(|| Error::field("depot", "is required"))?;
                let depot = hc.kernel.get_tx(&system, hc.tx, "Depot", depot, false).await?;
                let start = place(&depot).ok_or_else(|| Error::field("depot", "needs its latitude and longitude to order the stops"))?;
                let stops = rows(doc, "stops");
                let places: Vec<Point> = stops
                    .iter()
                    .map(place)
                    .collect::<Option<_>>()
                    .ok_or_else(|| Error::field("stops", "each stop needs its latitude and longitude to order them"))?;
                let opens: Vec<Option<String>> = stops.iter().map(|r| s(r, "window_from").and_then(clock)).collect();
                let order = by_windows(nearest_first(start, &places), &opens);
                let reordered: Vec<Value> = order.into_iter().map(|i| Value::Object(stops[i].clone())).collect();
                let saved = hc.kernel.update_tx(&system, hc.tx, "Trip", trip, obj(json!({"stops": reordered})), None).await?;
                Ok(Some(json!({"distance_km": saved.get("distance_km"), "stops": rows(&saved, "stops").iter().map(|r| s(r, "address")).collect::<Vec<_>>()})))
            }
            "record_weight" => {
                if s(doc, "carried_by") == Some("Carrier") {
                    return Err(Error::invalid("a carrier weighs its own load"));
                }
                let kg = params["weight_kg"].as_str().map(str::to_string).or_else(|| params["weight_kg"].as_f64().map(|f| f.to_string()));
                let kg: Decimal = kg
                    .and_then(|k| k.trim().parse().ok())
                    .filter(|k: &Decimal| *k > Decimal::ZERO)
                    .ok_or_else(|| Error::field("weight_kg", "the load as weighed, in kg, more than nothing"))?;
                let note =
                    params["note"].as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| Error::field("note", "say where and how it was weighed"))?;
                // Reconciled with what is known: a weighing lighter than the goods of known weight is wrong.
                let known = d(doc, "total_weight");
                if kg < known {
                    return Err(Error::field("weight_kg", format!("the goods whose weight is known weigh {known} kg: a weighed load is not less")));
                }
                let by = if hc.ctx.email.is_empty() { hc.ctx.user.to_string() } else { hc.ctx.email.clone() };
                let at = now.clone();
                hc.kernel
                    .set_values_tx(
                        &system,
                        hc.tx,
                        "Trip",
                        trip,
                        obj(json!({"measured_weight_kg": money(kg), "measured_by": by, "measured_at": at, "measured_note": note.chars().take(300).collect::<String>(), "measured_for": weighed_for(doc)})),
                    )
                    .await?;
                Ok(Some(json!({"measured_weight_kg": money(kg)})))
            }
            "dispatch" => {
                dispatchable(hc, doc).await?;
                hc.kernel.set_values_tx(&system, hc.tx, "Trip", trip, obj(json!({"status": "Dispatched", "dispatched_at": now}))).await?;
                // The notes carry what they went out on: the vehicle, or the carrier and its reference.
                let (vehicle_no, transporter): (Option<String>, String) = if s(doc, "carried_by") == Some("Carrier") {
                    let name: Option<String> = sqlx::query_scalar("select supplier_name from e_supplier where tenant_id = $1 and id = $2")
                        .bind(hc.ctx.tenant)
                        .bind(id(doc, "carrier"))
                        .fetch_optional(&mut **hc.tx)
                        .await?;
                    (s(doc, "carrier_reference").map(str::to_string), name.unwrap_or_default())
                } else {
                    let registration = sqlx::query_scalar("select registration from e_vehicle where tenant_id = $1 and id = $2")
                        .bind(hc.ctx.tenant)
                        .bind(id(doc, "vehicle"))
                        .fetch_optional(&mut **hc.tx)
                        .await?;
                    (registration, "Own fleet".to_string())
                };
                for note in rows(doc, "stops").iter().filter_map(|r| id(r, "delivery_note")) {
                    hc.kernel.set_values_tx(&system, hc.tx, "DeliveryNote", note, obj(json!({"vehicle_no": vehicle_no, "transporter": transporter}))).await?;
                }
                // Where Maps is installed each customer has a link first, then the customers are told it is out, once each stop.
                crate::maps::on_dispatch(hc, trip).await?;
                crate::notify::out_for_delivery(hc, trip).await?;
                Ok(Some(json!({"status": "Dispatched"})))
            }
            "complete" => {
                let open: Vec<i64> =
                    rows(doc, "stops").iter().filter(|r| status(r, "Pending") == "Pending").filter_map(|r| r.get("sequence").and_then(Value::as_i64)).collect();
                if !open.is_empty() {
                    return Err(Error::invalid(format!("stops {open:?} have no proof of delivery yet")));
                }
                // Its cost: the distance at the vehicle's rate, when both are known.
                let rate: Option<Decimal> = sqlx::query_scalar("select cost_per_km from e_vehicle where tenant_id = $1 and id = $2")
                    .bind(hc.ctx.tenant)
                    .bind(id(doc, "vehicle"))
                    .fetch_optional(&mut **hc.tx)
                    .await?
                    .flatten();
                // By the roads where the router gave the trip's, else the straight line.
                let km = ["lmap_road_km", "distance_km"].into_iter().find(|k| doc.get(*k).is_some_and(|v| !v.is_null())).map(|k| d(doc, k));
                // A carrier's trip costs what was agreed with it, when something was.
                let cost = if s(doc, "carried_by") == Some("Carrier") {
                    Some(d(doc, "agreed_freight")).filter(|f| *f > Decimal::ZERO).map(|f| money(f.round_dp(2)))
                } else {
                    km.zip(rate).map(|(km, rate)| money((km * rate).round_dp(2)))
                };
                hc.kernel.set_values_tx(&system, hc.tx, "Trip", trip, obj(json!({"status": "Completed", "completed_at": now, "cost": cost}))).await?;
                // Its cost in the books where the settings say so; when the books refuse, the trip is completed all the same and says why.
                let done = hc.kernel.get_tx(&system, hc.tx, "Trip", trip, false).await?;
                let (entry, why) = match crate::books::post(hc, &done, None).await {
                    Ok(crate::books::Posted::Entry(entry, _)) => (Some(entry), None),
                    Ok(crate::books::Posted::Skipped(_)) => (None, None),
                    // A busy database is not the books' refusal: the whole action runs again.
                    Err(e @ (Error::Retryable(_) | Error::Db(_))) => return Err(e),
                    Err(e) => (None, Some(e.to_string().chars().take(300).collect::<String>())),
                };
                if entry.is_some() || why.is_some() {
                    hc.kernel.set_values_tx(&system, hc.tx, "Trip", trip, obj(json!({"cost_entry": entry, "cost_not_posted": why}))).await?;
                }
                Ok(Some(json!({"status": "Completed", "cost": cost, "cost_entry": entry, "cost_not_posted": why})))
            }
            "post_cost" => match crate::books::post(hc, doc, crate::books::day(params.get("posting_date"))).await? {
                crate::books::Posted::Skipped(why) => Err(Error::invalid(format!("its cost is not posted: {why}"))),
                crate::books::Posted::Entry(entry, number) => {
                    hc.kernel.set_values_tx(&system, hc.tx, "Trip", trip, obj(json!({"cost_entry": entry, "cost_not_posted": null}))).await?;
                    Ok(Some(json!({"entity": "JournalEntry", "id": entry, "number": number, "cost": money(d(doc, "cost"))})))
                }
            },
            "record_proof" => crate::pod::record(hc, doc, params).await.map(Some),
            "cancel_trip" => {
                if rows(doc, "stops").iter().any(|r| matches!(status(r, "Pending"), "Delivered" | "Collected")) {
                    return Err(Error::invalid("some of this trip is delivered or collected: complete it, failing the rest"));
                }
                hc.kernel.set_values_tx(&system, hc.tx, "Trip", trip, obj(json!({"status": "Cancelled"}))).await?;
                Ok(Some(json!({"status": "Cancelled"})))
            }
            _ => Ok(None),
        }
    }
}

/// What a weighing was of: the trip's stops as they were weighed. Stops changed since make it stale.
fn weighed_for(doc: &Doc) -> String {
    ferrum_kernel::receipt::digest("logistics.trip.weighed", None, &json!(route(doc)))
}

/// Refused unless the trip has stops, its vehicle is on the road and carries the load, its driver
/// is active and licensed on the day, and neither is out on another trip that day.
async fn dispatchable(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
    let tenant = hc.ctx.tenant;
    if rows(doc, "stops").is_empty() {
        return Err(Error::field("stops", "a trip goes somewhere: add its stops"));
    }
    let day = s(doc, "date").ok_or_else(|| Error::field("date", "is required"))?.to_string();
    // An outside carrier brings its own vehicle and driver: only that it is a carrier we may still use.
    if s(doc, "carried_by") == Some("Carrier") {
        let carrier: Option<(String, Option<bool>)> = sqlx::query_as("select supplier_name, disabled from e_supplier where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(id(doc, "carrier"))
            .fetch_optional(&mut **hc.tx)
            .await?;
        let (name, disabled) = carrier.ok_or_else(|| Error::field("carrier", "is required"))?;
        if disabled == Some(true) {
            return Err(Error::field("carrier", format!("{name} is disabled")));
        }
        return Ok(());
    }
    let (vehicle, driver) = (id(doc, "vehicle"), id(doc, "driver"));
    let v: (String, Option<String>, Option<Decimal>) =
        sqlx::query_as("select registration, status, capacity_kg from e_vehicle where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(vehicle)
            .fetch_optional(&mut **hc.tx)
            .await?
            .ok_or_else(|| Error::field("vehicle", "is required"))?;
    if v.1.as_deref() == Some("Off Road") {
        return Err(Error::field("vehicle", format!("{} is off the road", v.0)));
    }
    // The load is what its goods weigh; where some have no weight, what it weighed, recorded for
    // these very stops (FEO-008). Unknown is not nothing.
    let weighed = doc
        .get("measured_weight_kg")
        .filter(|w| !w.is_null())
        .map(|_| d(doc, "measured_weight_kg"))
        .filter(|_| s(doc, "measured_for") == Some(weighed_for(doc).as_str()));
    let load = match (weighed, doc.get("weight_unknown") == Some(&json!(true))) {
        (Some(w), _) => w,
        (None, true) => {
            let missing: Vec<String> = rows(doc, "stops").iter().filter_map(|r| s(r, "unweighed").map(str::to_string)).collect();
            return Err(Error::field(
                "stops",
                format!(
                    "the weight of {} is not known: weigh the load and record it (Record the Weighed Load), or give those items their weight",
                    missing.join(", ")
                ),
            ));
        }
        (None, false) => d(doc, "total_weight"),
    };
    let capacity = v.2.unwrap_or_default();
    if load > capacity {
        return Err(Error::field("vehicle", format!("{} carries {} kg, and the load is {} kg", v.0, capacity.normalize(), load.normalize())));
    }
    // What its load space and pallets hold, where the vehicle says: an empty capacity is not checked.
    let (cap_m3, cap_pallets): (Option<Decimal>, Option<i64>) =
        sqlx::query_as("select capacity_m3, capacity_pallets from e_vehicle where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(vehicle)
            .fetch_one(&mut **hc.tx)
            .await?;
    if let Some(cap) = cap_m3.filter(|c| *c > Decimal::ZERO) {
        let missing: Vec<String> = rows(doc, "stops").iter().filter_map(|r| s(r, "unmeasured").map(str::to_string)).collect();
        if !missing.is_empty() {
            return Err(Error::field(
                "stops",
                format!(
                    "the volume of {} is not known, and {} states a volume capacity: give those items their volume, or type the stops'",
                    missing.join(", "),
                    v.0
                ),
            ));
        }
        let volume = d(doc, "total_volume_m3");
        if volume > cap {
            return Err(Error::field("vehicle", format!("{} holds {} m3, and the load is {} m3", v.0, cap.normalize(), volume.normalize())));
        }
    }
    if let Some(cap) = cap_pallets.filter(|c| *c > 0) {
        let pallets = doc.get("total_pallets").and_then(Value::as_i64).unwrap_or(0);
        if pallets > cap {
            return Err(Error::field("vehicle", format!("{} takes {cap} pallets, and the load is {pallets} pallets", v.0)));
        }
    }
    let dr: (String, Option<String>, Option<chrono::NaiveDate>) =
        sqlx::query_as("select full_name, status, licence_expires_on from e_driver where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(driver)
            .fetch_optional(&mut **hc.tx)
            .await?
            .ok_or_else(|| Error::field("driver", "is required"))?;
    if dr.1.as_deref() != Some("Active") {
        return Err(Error::field("driver", format!("{} is not active", dr.0)));
    }
    let on = chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d").map_err(|_| Error::field("date", "is a date"))?;
    if dr.2.is_none_or(|e| e < on) {
        return Err(Error::field("driver", format!("{}'s licence is not valid on {day}", dr.0)));
    }
    // The database holds this (the exclusions on Trip, which also refuse the one of two dispatched
    // at once that commits second); this names the trip that is out.
    let busy: Option<String> = sqlx::query_scalar(
        "select number from e_trip where tenant_id = $1 and \"date\" = $2 and status = 'Dispatched' and id <> $5 and (vehicle = $3 or driver = $4) limit 1",
    )
    .bind(tenant)
    .bind(on)
    .bind(vehicle)
    .bind(driver)
    .bind(id(doc, "id"))
    .fetch_optional(&mut **hc.tx)
    .await?;
    if let Some(other) = busy {
        return Err(Error::invalid(format!("the vehicle or the driver is out on {other} that day")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{by_windows, clock};

    #[test]
    fn windows_order_the_day() {
        assert_eq!((clock("9:05"), clock("23:59"), clock("24:00"), clock("noon")), (Some("09:05".into()), Some("23:59".into()), None, None));
        let opens = [Some("14:00".to_string()), None, Some("09:00".to_string()), Some("09:00".to_string())];
        // Nearest first is 3, 0, 1, 2: the windowless stop goes first, then by opening, nearest first among equals.
        assert_eq!(by_windows(vec![3, 0, 1, 2], &opens), vec![1, 3, 2, 0]);
    }
}
