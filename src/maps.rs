//! The connector with Maps (S6 L2), live only where `logistics_maps` is installed. A stop with no place has it found from
//! its address; a trip's stops, or a depot's day of planned trips, are put to Maps as a route plan (each trip a vehicle,
//! each stop a job, in its window, within the vehicle's weight, volume and pallets) and applied all or nothing when it
//! is ready; a trip going out gives each customer a link to follow it and an arrival time; a proof ends the stop's link;
//! a completed trip is priced by the roads when the router answered for them. Nothing here is ever the reason a trip
//! cannot be saved or sent: Maps being absent, refusing or late leaves Logistics' own straight-line way as it was.
//!
//! Maps' answers come as events (`maps.request.done`, `maps.plan.done`, `maps.share.eta_changed`), which the sink below
//! applies once each, by what the record says it is waiting for. Reads of Maps' records are the system's: a dispatcher
//! holds no Maps role, and the plan's answer is copied onto this app's own Day Plan, which is what a dispatcher reads.

use crate::trips::place;
use crate::{obj, status};
use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use ferrum_domain::util::{d, elevated, id, money, rows, s};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, EventSink, HookCtx, Kernel, Result, Tx};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

/// The connector's package.
pub(crate) const PACKAGE: &str = "logistics_maps";

/// How far either side of a planned arrival a customer is told.
const ETA_SLACK: Duration = Duration::minutes(30);

fn uid(v: &Value) -> Option<Uuid> {
    v.as_str().and_then(|v| v.parse().ok())
}

/// Whether this workspace has the connector: its fields are on the trip.
pub(crate) fn installed(ctx: &Ctx) -> bool {
    ctx.schema.entity("Trip").is_some_and(|e| e.field("lmap_share").is_some())
}

fn zone(ctx: &Ctx) -> chrono_tz::Tz {
    ctx.schema.timezone.parse().unwrap_or(chrono_tz::Tz::UTC)
}

/// `HH:MM` on `day` in `tz`, as a time with its offset.
fn at(tz: chrono_tz::Tz, day: NaiveDate, hhmm: &str) -> Option<String> {
    let t = chrono::NaiveTime::parse_from_str(hhmm.trim(), "%H:%M").ok()?;
    tz.from_local_datetime(&day.and_time(t)).earliest().map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, false))
}

fn day_of(doc: &Doc) -> Result<NaiveDate> {
    s(doc, "date").and_then(|v| NaiveDate::parse_from_str(v.get(..10).unwrap_or(v), "%Y-%m-%d").ok()).ok_or_else(|| Error::field("date", "is a date"))
}

/// What a customer is told of when the vehicle gets there: half an hour either side of the planned arrival (the
/// arrival Maps last gave, when it has), on the workspace's clock. Empty when nothing is known.
pub(crate) fn eta_window(ctx: &Ctx, stop: &Doc) -> String {
    let when = s(stop, "lmap_eta").or_else(|| s(stop, "lmap_planned_arrival")).and_then(|v| DateTime::parse_from_rfc3339(v).ok());
    let Some(when) = when else { return String::new() };
    let tz = zone(ctx);
    let local = |t: DateTime<Utc>| t.with_timezone(&tz).format("%H:%M").to_string();
    let when = when.with_timezone(&Utc);
    format!("{}-{}", local(when - ETA_SLACK), local(when + ETA_SLACK))
}

/// Maps' operation `capability`, as this app's use of it, in the caller's transaction.
async fn call(k: &Kernel, ctx: &Ctx, tx: &mut Tx, capability: &str, input: Value, key: Option<String>) -> Result<Value> {
    let mut ask = Invocation::new(capability, input);
    if let Some(key) = key {
        ask = ask.key(key);
    }
    Ok(k.call_tx(&crate::keys::handle(k)?, ctx, tx, &ask).await?.result)
}

/// An error a busy database or a lost race gives: the whole action runs again. Any other refusal of Maps is its own.
fn busy(e: &Error) -> bool {
    matches!(e, Error::Retryable(_) | Error::Db(_))
}

// ---------------------------------------------------------------- the trip's side

pub struct TripHook;

#[async_trait]
impl DocHook for TripHook {
    fn name(&self) -> &'static str {
        "logistics.maps_trip"
    }

    fn after(&self) -> &'static [&'static str] {
        &["logistics.trip"]
    }

    /// A stop whose address has no place yet, or whose place Maps once gave for an address since changed, is asked of
    /// Maps once for that address. A place a person typed is never asked for, nor overwritten. A refusal of Maps does
    /// not fail the save.
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, _old: Option<&Doc>) -> Result<()> {
        if matches!(status(doc, "Planned"), "Completed" | "Cancelled") {
            return Ok(());
        }
        let Some(trip) = id(doc, "id") else { return Ok(()) };
        let mut stops = rows(doc, "stops");
        let mut changed = false;
        for r in stops.iter_mut().filter(|r| status(r, "Pending") == "Pending") {
            let (Some(stop), Some(address)) = (id(r, "id"), s(r, "address").map(str::trim).filter(|a| !a.is_empty()).map(str::to_string)) else { continue };
            let digest = ferrum_kernel::receipt::digest("logistics.maps.address", None, &json!(address.to_lowercase()));
            let located = s(r, "lmap_located").map(str::to_string);
            let stale = s(r, "lmap_address_digest") != Some(digest.as_str());
            if !stale || (place(r).is_some() && located.as_deref() != Some("Located")) {
                continue;
            }
            let input = json!({"values": {"kind": "Geocode", "query": address.chars().take(500).collect::<String>(), "subject_entity": "TripStop", "subject_id": stop.to_string()}});
            match call(hc.kernel, hc.ctx, hc.tx, "maps.map_request.create", input, Some(format!("geocode:{stop}:{digest}"))).await {
                Ok(made) => {
                    r.insert("lmap_geocode_request".into(), made["id"].clone());
                    r.insert("lmap_address_digest".into(), json!(digest));
                    r.insert("lmap_located".into(), json!("Pending"));
                    if located.as_deref() == Some("Located") {
                        r.insert("latitude".into(), Value::Null);
                        r.insert("longitude".into(), Value::Null);
                    }
                    changed = true;
                }
                Err(e) if busy(&e) => return Err(e),
                Err(_) => {} // Maps is not there to ask: the stop keeps what it had
            }
        }
        if changed {
            let stops: Vec<Value> = stops.into_iter().map(Value::Object).collect();
            hc.kernel.update_tx(&elevated(hc.ctx), hc.tx, "Trip", trip, obj(json!({"stops": stops})), None).await?;
        }
        Ok(())
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        match name {
            "optimise" => ask_plan(hc, Some(doc), None).await.map(Some),
            "share_location" => share_location(hc, doc).await.map(Some),
            _ => Ok(None),
        }
    }
}

pub struct DepotHook;

#[async_trait]
impl DocHook for DepotHook {
    fn name(&self) -> &'static str {
        "logistics.maps_depot"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if name != "plan_day" {
            return Ok(None);
        }
        let day = crate::books::day(params.get("date")).ok_or_else(|| Error::field("date", "is the day to plan"))?;
        ask_plan(hc, None, Some((doc, day))).await.map(Some)
    }
}

/// A depot's day, or one trip, as Maps' problem: each trip of an own fleet a vehicle (from the depot, to the depot, in its
/// opening hours, with its three capacities), each stop a job in its window with its goods' weight, volume and pallets.
async fn ask_plan(hc: &mut HookCtx<'_>, one: Option<&Doc>, day: Option<(&Doc, NaiveDate)>) -> Result<Value> {
    let system = elevated(hc.ctx);
    let tenant = hc.ctx.tenant;
    let (depot_doc, on, trips): (Doc, NaiveDate, Vec<Doc>) = match (one, day) {
        (Some(trip), _) => {
            let depot = id(trip, "depot").ok_or_else(|| Error::field("depot", "is required"))?;
            (hc.kernel.get_tx(&system, hc.tx, "Depot", depot, false).await?, day_of(trip)?, vec![trip.clone()])
        }
        (None, Some((depot, on))) => {
            let depot_id = id(depot, "id").ok_or_else(|| Error::internal("a depot without an id"))?;
            let found: Vec<Uuid> = sqlx::query_scalar(
                "select id from e_trip where tenant_id = $1 and depot = $2 and \"date\" = $3 and status = 'Planned' and carried_by <> 'Carrier' order by number",
            )
            .bind(tenant)
            .bind(depot_id)
            .bind(on)
            .fetch_all(&mut **hc.tx)
            .await?;
            let mut trips = Vec::new();
            for t in found {
                trips.push(hc.kernel.get_tx(&system, hc.tx, "Trip", t, false).await?);
            }
            (depot.clone(), on, trips)
        }
        _ => return Err(Error::internal("nothing to plan")),
    };
    let trips: Vec<Doc> = trips.into_iter().filter(|t| !rows(t, "stops").is_empty()).collect();
    if trips.is_empty() {
        return Err(Error::invalid("there is no planned trip with stops to plan that day"));
    }
    let depot_at = place(&depot_doc).ok_or_else(|| Error::field("depot", "needs its latitude and longitude to plan from it"))?;
    let tz = zone(hc.ctx);
    let (opens, closes) = (s(&depot_doc, "opens_at").unwrap_or("08:00"), s(&depot_doc, "closes_at").unwrap_or("18:00"));
    let shift = json!({"from": at(tz, on, opens), "to": at(tz, on, closes)});
    if shift["from"].is_null() || shift["to"].is_null() {
        return Err(Error::field("depot", "its opening hours are times like 08:00"));
    }
    let minutes_default = depot_doc.get("stop_minutes").and_then(Value::as_i64).unwrap_or(5);
    let here = json!({"lat": depot_at.0, "lng": depot_at.1});
    let (mut vehicles, mut jobs, mut versions, mut types) = (Vec::new(), Vec::new(), serde_json::Map::new(), HashSet::new());
    for trip in &trips {
        let trip_id = id(trip, "id").ok_or_else(|| Error::internal("a trip without an id"))?;
        let number = s(trip, "number").unwrap_or_default().to_string();
        let v: (String, Option<Decimal>, Option<Decimal>, Option<i64>, Option<Decimal>, Option<String>) = sqlx::query_as(
            "select registration, capacity_kg, capacity_m3, capacity_pallets, cost_per_km, vehicle_type from e_vehicle where tenant_id = $1 and id = $2",
        )
        .bind(tenant)
        .bind(id(trip, "vehicle"))
        .fetch_optional(&mut **hc.tx)
        .await?
        .ok_or_else(|| Error::field("vehicle", format!("{number} has no vehicle")))?;
        types.insert(v.5.clone().unwrap_or_default());
        // A capacity the vehicle does not state is not a limit: Maps counts an absent one as none carried, so it is given as open.
        let capacity = json!({
            "weight_kg": money(v.1.unwrap_or_default()),
            "volume_m3": v.2.filter(|c| *c > Decimal::ZERO).map_or_else(|| json!("1000000"), money),
            "pallets": v.3.filter(|c| *c > 0).unwrap_or(1_000_000),
        });
        let mut vehicle = json!({"ref": trip_id.to_string(), "label": v.0, "start": here, "end": here, "shift": shift, "capacity": capacity});
        if let Some(rate) = v.4.filter(|r| *r > Decimal::ZERO) {
            vehicle["cost_per_km"] = money(rate);
        }
        vehicles.push(vehicle);
        for (i, r) in rows(trip, "stops").iter().enumerate() {
            let stop = id(r, "id").ok_or_else(|| Error::internal("a stop without an id"))?;
            let (la, lo) = place(r).ok_or_else(|| {
                Error::field("stops", format!("{number}: stop {} has no place yet: its address is being found, or give its latitude and longitude", i + 1))
            })?;
            let window = |k: &str| s(r, k).and_then(crate::trips::clock);
            let (from, to) = (window("window_from"), window("window_to"));
            let windows = match (&from, &to) {
                (None, None) => json!([]),
                _ => json!([{"from": at(tz, on, from.as_deref().unwrap_or("00:00")), "to": at(tz, on, to.as_deref().unwrap_or("23:59"))}]),
            };
            let whole = |k: &str| r.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(0);
            jobs.push(json!({
                "ref": stop.to_string(),
                "kind": if s(r, "kind") == Some("Collection") { "pickup" } else { "delivery" },
                "place": {"lat": la, "lng": lo},
                "minutes": r.get("service_minutes").filter(|v| !v.is_null()).and_then(Value::as_i64).unwrap_or(minutes_default),
                "windows": windows,
                "demand": {"weight_kg": money(d(r, "weight_kg")), "volume_m3": money(d(r, "volume_m3")), "pallets": whole("pallets")},
            }));
        }
        versions.insert(trip_id.to_string(), json!(stops_digest(trip)));
    }
    let profile = match types.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["Truck"] => "Truck",
        ["Bike"] => "Bike",
        _ => "Car",
    };
    let problem = json!({"vehicles": vehicles, "jobs": jobs});
    let (scope, trip_link) = if one.is_some() { ("Trip", trips[0].get("id").cloned()) } else { ("Day", None) };
    let depot_id = depot_doc.get("id").cloned().unwrap_or(Value::Null);
    let plan = hc
        .kernel
        .insert_tx(
            &system,
            hc.tx,
            "DayPlan",
            obj(json!({"scope": scope, "depot": depot_id, "plan_date": on.to_string(), "trip": trip_link, "status": "Queued", "versions": versions})),
        )
        .await?;
    let plan_id = id(&plan, "id").ok_or_else(|| Error::internal("a day plan without an id"))?;
    let digest = ferrum_kernel::receipt::digest("logistics.maps.problem", None, &problem);
    let input = json!({"values": {
        "plan_date": on.to_string(), "time_zone": hc.ctx.schema.timezone, "profile": profile, "problem": problem,
        "max_seconds": 10, "subject_entity": "DayPlan", "subject_id": plan_id.to_string(),
    }});
    let asked = call(hc.kernel, hc.ctx, hc.tx, "maps.route_plan.create", input, Some(format!("plan:{plan_id}:{digest}"))).await?;
    hc.kernel.set_values_tx(&system, hc.tx, "DayPlan", plan_id, obj(json!({"plan": asked["id"]}))).await?;
    Ok(json!({"plan": plan_id}))
}

/// What a trip's stops are as far as a plan goes: if any of it changes, the plan was of another day.
fn stops_digest(trip: &Doc) -> String {
    const WHAT: [&str; 14] = [
        "id",
        "kind",
        "address",
        "latitude",
        "longitude",
        "window_from",
        "window_to",
        "weight_kg",
        "volume_m3",
        "pallets",
        "service_minutes",
        "delivery_note",
        "return_note",
        "customer",
    ];
    let stops: Vec<Value> =
        rows(trip, "stops").iter().map(|r| Value::Array(WHAT.iter().map(|k| r.get(*k).cloned().unwrap_or(Value::Null)).collect())).collect();
    ferrum_kernel::receipt::digest("logistics.maps.stops", None, &json!({"status": status(trip, "Planned"), "stops": stops}))
}

/// The trip's driver has a phone tracker in Maps, named on the driver's record.
async fn share_location(hc: &mut HookCtx<'_>, trip: &Doc) -> Result<Value> {
    if !crate::pod::drives(hc, trip).await? {
        return Err(Error::Forbidden("only the trip's driver shares their phone's position".into()));
    }
    let driver = id(trip, "driver").ok_or_else(|| Error::field("driver", "is required"))?;
    let held: Option<(String, Option<Uuid>)> =
        sqlx::query_as("select full_name, lmap_tracker from e_driver where tenant_id = $1 and id = $2 for no key update")
            .bind(hc.ctx.tenant)
            .bind(driver)
            .fetch_optional(&mut **hc.tx)
            .await?;
    let (name, tracker) = held.ok_or_else(|| Error::NotFound("driver".into()))?;
    if let Some(tracker) = tracker {
        return Ok(json!({"tracker": tracker}));
    }
    let input = json!({"values": {"label": name, "kind": "Phone", "subject_entity": "Driver", "subject_id": driver.to_string()}});
    let made = call(hc.kernel, hc.ctx, hc.tx, "maps.location_tracker.create", input, Some(format!("tracker:Driver:{driver}"))).await?;
    hc.kernel.set_values_tx(&elevated(hc.ctx), hc.tx, "Driver", driver, obj(json!({"lmap_tracker": made["id"]}))).await?;
    Ok(json!({"tracker": made["id"]}))
}

// ---------------------------------------------------------------- applying a plan

pub struct PlanHook;

#[async_trait]
impl DocHook for PlanHook {
    fn name(&self) -> &'static str {
        "logistics.maps_plan"
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, _params: &Value) -> Result<Option<Value>> {
        if name != "apply_plan" {
            return Ok(None);
        }
        apply(hc, doc).await.map(Some)
    }
}

/// The plan's answer applied to every trip it covers, all or nothing: the trips are locked in order of their id and each
/// must be planned still and as it was; the delivery and return notes they carry are locked in order of their id; stops that
/// move leave their old trip before they join the new one, so each trip's own checks (a note on one open trip, weights,
/// windows) see what the day will be; any refusal takes the whole of it back.
async fn apply(hc: &mut HookCtx<'_>, plan: &Doc) -> Result<Value> {
    let system = elevated(hc.ctx);
    let plan_id = id(plan, "id").ok_or_else(|| Error::internal("a day plan without an id"))?;
    // The plan's own row first: two applies at once take turns, and the second finds it applied.
    let held: Option<String> = sqlx::query_scalar("select status from e_day_plan where tenant_id = $1 and id = $2 for no key update")
        .bind(hc.ctx.tenant)
        .bind(plan_id)
        .fetch_optional(&mut **hc.tx)
        .await?;
    if held.as_deref() != Some("Ready") {
        return Err(Error::invalid(format!("the plan is {} and cannot be applied", held.unwrap_or_default().to_lowercase())));
    }
    let versions: BTreeMap<Uuid, String> = plan
        .get("versions")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    // Locked and checked, in order of id.
    let mut trips: BTreeMap<Uuid, Doc> = BTreeMap::new();
    for (trip, planned) in &versions {
        let now = hc.kernel.get_tx(&system, hc.tx, "Trip", *trip, true).await?;
        let number = s(&now, "number").unwrap_or_default().to_string();
        if status(&now, "Planned") != "Planned" {
            return Err(Error::invalid(format!("{number} is {} now: plan the day again", status(&now, "Planned").to_lowercase())));
        }
        if stops_digest(&now) != *planned {
            return Err(Error::invalid(format!("{number} changed since the day was planned: the day changed, plan it again")));
        }
        trips.insert(*trip, now);
    }
    let result = plan.get("result").cloned().unwrap_or(Value::Null);
    let road = s(plan, "matrix") == Some("Road");
    let mut original: HashMap<Uuid, (Uuid, Doc)> = HashMap::new();
    for (trip, doc) in &trips {
        for r in rows(doc, "stops") {
            if let Some(stop) = id(&r, "id") {
                original.insert(stop, (*trip, r));
            }
        }
    }
    // Each trip's stops as the plan gives them, with the plan's arrival and leg for each; stops it left out stay on their trip, after.
    let mut given: BTreeMap<Uuid, Vec<(Uuid, Option<String>, Option<i64>)>> = trips.keys().map(|t| (*t, Vec::new())).collect();
    let mut placed = HashSet::new();
    let mut km: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    for route in result["routes"].as_array().cloned().unwrap_or_default() {
        let trip = uid(&route["vehicle"]).filter(|t| trips.contains_key(t)).ok_or_else(|| Error::invalid("the plan names a trip it was not asked about"))?;
        for st in route["stops"].as_array().cloned().unwrap_or_default() {
            let stop = uid(&st["job"]).filter(|j| original.contains_key(j)).ok_or_else(|| Error::invalid("the plan names a stop it was not asked about"))?;
            if !placed.insert(stop) {
                return Err(Error::invalid("the plan gives a stop to two trips"));
            }
            // The stop's start: when the vehicle arrives early it waits for the window, and the customer is told when it is served.
            let start = st["start"].as_str().or_else(|| st["arrive"].as_str()).map(str::to_string);
            given.entry(trip).or_default().push((stop, start, st["leg_seconds"].as_i64()));
        }
        if let Some(m) = route["distance_m"].as_f64().and_then(Decimal::from_f64_retain) {
            km.insert(trip, (m / Decimal::from(1000)).round_dp(1));
        }
    }
    for (stop, (trip, _)) in &original {
        if !placed.contains(stop) {
            given.entry(*trip).or_default().push((*stop, None, None));
        }
    }
    // The notes, locked together in order of their id before any trip is saved.
    let mut notes: Vec<Uuid> = original.values().flat_map(|(_, r)| [id(r, "delivery_note"), id(r, "return_note")]).flatten().collect();
    notes.sort();
    notes.dedup();
    sqlx::query("select id from e_delivery_note where tenant_id = $1 and id = any($2) order by id for no key update")
        .bind(hc.ctx.tenant)
        .bind(&notes)
        .fetch_all(&mut **hc.tx)
        .await?;
    // First what each trip keeps, then what it is given.
    let mut moved = 0;
    for (trip, list) in &given {
        let keeps: HashSet<Uuid> = list.iter().map(|(stop, _, _)| *stop).collect();
        let current = rows(&trips[trip], "stops");
        if current.iter().any(|r| id(r, "id").is_some_and(|i| !keeps.contains(&i))) {
            let kept: Vec<Value> = current.into_iter().filter(|r| id(r, "id").is_some_and(|i| keeps.contains(&i))).map(Value::Object).collect();
            hc.kernel.update_tx(&system, hc.tx, "Trip", *trip, obj(json!({"stops": kept})), None).await?;
        }
    }
    for (trip, list) in &given {
        let new: Vec<Value> = list
            .iter()
            .map(|(stop, arrive, leg)| {
                let (from, row) = &original[stop];
                if from != trip {
                    moved += 1;
                }
                let mut row = row.clone();
                row.insert("lmap_planned_arrival".into(), arrive.clone().map_or(Value::Null, Value::from));
                row.insert("lmap_leg_seconds".into(), leg.map_or(Value::Null, Value::from));
                Value::Object(row)
            })
            .collect();
        let road_km = km.get(trip).filter(|_| road && !new.is_empty()).map_or(Value::Null, |k| json!(k.to_string()));
        hc.kernel
            .update_tx(
                &system,
                hc.tx,
                "Trip",
                *trip,
                obj(json!({"stops": new, "lmap_plan": plan_id.to_string(), "lmap_road_km": road_km, "lmap_shape": null})),
                None,
            )
            .await?;
        // Where the router answered for roads, the trip's roads are drawn: asked once for this order.
        if road {
            let after = hc.kernel.get_tx(&system, hc.tx, "Trip", *trip, false).await?;
            if let Some(points) = route_points(hc, &after).await? {
                let digest = ferrum_kernel::receipt::digest("logistics.maps.route", None, &points);
                let input = json!({"values": {"kind": "Route", "points": points, "subject_entity": "Trip", "subject_id": trip.to_string()}});
                match call(hc.kernel, hc.ctx, hc.tx, "maps.map_request.create", input, Some(format!("shape:{trip}:{digest}"))).await {
                    Ok(made) => {
                        hc.kernel.set_values_tx(&system, hc.tx, "Trip", *trip, obj(json!({"lmap_route_request": made["id"]}))).await?;
                    }
                    Err(e) if busy(&e) => return Err(e),
                    Err(_) => {}
                }
            }
        }
    }
    hc.kernel.set_values_tx(&system, hc.tx, "DayPlan", plan_id, obj(json!({"status": "Applied", "applied_at": Utc::now().to_rfc3339()}))).await?;
    Ok(json!({"status": "Applied", "trips": trips.len(), "moved": moved}))
}

/// The depot, each stop in order, and the depot again, for a route request; none when a place is missing or it is one point.
async fn route_points(hc: &mut HookCtx<'_>, trip: &Doc) -> Result<Option<Value>> {
    let depot: Option<(Option<Decimal>, Option<Decimal>)> = sqlx::query_as("select latitude, longitude from e_depot where tenant_id = $1 and id = $2")
        .bind(hc.ctx.tenant)
        .bind(id(trip, "depot"))
        .fetch_optional(&mut **hc.tx)
        .await?;
    let Some(start) = depot.and_then(|(a, b)| Some((a?.to_f64()?, b?.to_f64()?))) else { return Ok(None) };
    let Some(mut points) = rows(trip, "stops").iter().map(|r| place(r).map(|(la, lo)| json!({"lat": la, "lng": lo}))).collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    if points.is_empty() || points.len() > 23 {
        return Ok(None);
    }
    let here = json!({"lat": start.0, "lng": start.1});
    points.insert(0, here.clone());
    points.push(here);
    Ok(Some(Value::Array(points)))
}

// ---------------------------------------------------------------- going out, and what happens at a stop

/// The tracker that follows a trip: the driver's phone or the vehicle's unit, whichever is on, the fresher where both are.
async fn tracker_of(hc: &mut HookCtx<'_>, trip: &Doc) -> Result<Option<Uuid>> {
    let tenant = hc.ctx.tenant;
    let ofs: [Option<Uuid>; 2] = [
        sqlx::query_scalar("select lmap_tracker from e_vehicle where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(id(trip, "vehicle"))
            .fetch_optional(&mut **hc.tx)
            .await?
            .flatten(),
        sqlx::query_scalar("select lmap_tracker from e_driver where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(id(trip, "driver"))
            .fetch_optional(&mut **hc.tx)
            .await?
            .flatten(),
    ];
    let wanted: Vec<Uuid> = ofs.iter().flatten().copied().collect();
    if wanted.is_empty() {
        return Ok(None);
    }
    let on: Vec<(Uuid, Option<String>)> =
        sqlx::query_as("select id, latest ->> 'at' from e_location_tracker where tenant_id = $1 and id = any($2) and sharing = 'On'")
            .bind(tenant)
            .bind(&wanted)
            .fetch_all(&mut **hc.tx)
            .await?;
    let when = |t: &Option<String>| t.as_deref().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp());
    // The vehicle's unit is listed first and the driver's phone last: a tie goes to the later, the driver's.
    Ok(ofs.iter().flatten().filter_map(|t| on.iter().find(|(i, _)| i == t)).max_by_key(|(_, at)| when(at)).map(|(i, _)| *i))
}

/// The trip has just gone out (called by `dispatch`, before its customers are told): where the depot says so and a
/// tracker is on, Maps opens one share of it with a link for each stop that has a place; the links are kept on the stops.
pub(crate) async fn on_dispatch(hc: &mut HookCtx<'_>, trip_id: Uuid) -> Result<()> {
    if !installed(hc.ctx) {
        return Ok(());
    }
    let system = elevated(hc.ctx);
    let trip = hc.kernel.get_tx(&system, hc.tx, "Trip", trip_id, true).await?;
    if id(&trip, "lmap_share").is_some() || s(&trip, "carried_by") == Some("Carrier") {
        return Ok(());
    }
    let follow: Option<bool> = sqlx::query_scalar("select lmap_notify_customers from e_depot where tenant_id = $1 and id = $2")
        .bind(hc.ctx.tenant)
        .bind(id(&trip, "depot"))
        .fetch_optional(&mut **hc.tx)
        .await?
        .flatten();
    if follow == Some(false) {
        return Ok(());
    }
    let Some(tracker) = tracker_of(hc, &trip).await? else { return Ok(()) };
    let (tz, day) = (zone(hc.ctx), day_of(&trip)?);
    let stops = rows(&trip, "stops");
    let shared: Vec<Value> = stops
        .iter()
        .filter(|r| status(r, "Pending") == "Pending")
        .filter_map(|r| {
            let (la, lo) = place(r)?;
            let window = |k: &str| s(r, k).and_then(crate::trips::clock).and_then(|t| at(tz, day, &t));
            let mut stop = json!({
                "ref": r.get("id")?, "label": if s(r, "kind") == Some("Collection") { "Your collection" } else { "Your delivery" },
                "place": {"lat": la, "lng": lo}, "minutes": r.get("service_minutes").and_then(Value::as_i64).unwrap_or(0),
            });
            if let (Some(from), Some(to)) = (window("window_from"), window("window_to")) {
                stop["window_from"] = json!(from);
                stop["window_to"] = json!(to);
            }
            if let Some(leg) = r.get("lmap_leg_seconds").and_then(Value::as_i64) {
                stop["leg_seconds"] = json!(leg);
            }
            Some(stop)
        })
        .collect();
    if shared.is_empty() {
        return Ok(());
    }
    let input = json!({"values": {"tracker": tracker.to_string(), "subject_entity": "Trip", "subject_id": trip_id.to_string(), "stops": shared}});
    let made = match call(hc.kernel, hc.ctx, hc.tx, "maps.location_share.create", input, Some(format!("share:Trip:{trip_id}"))).await {
        Ok(made) => made,
        Err(e) if busy(&e) => return Err(e),
        Err(_) => return Ok(()), // no link: the customers are told all the same, with the window
    };
    let links: HashMap<String, String> = made["stops"]
        .as_array()
        .map(|a| a.iter().filter_map(|r| Some((r["ref"].as_str()?.to_string(), r["link"].as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let stops: Vec<Value> = stops
        .into_iter()
        .map(|mut r| {
            if let Some(link) = r.get("id").and_then(Value::as_str).and_then(|i| links.get(i)) {
                r.insert("lmap_link".into(), json!(link));
            }
            Value::Object(r)
        })
        .collect();
    hc.kernel.update_tx(&system, hc.tx, "Trip", trip_id, obj(json!({"stops": stops, "lmap_share": made["id"]})), None).await?;
    Ok(())
}

/// A stop was proved: where a share follows the trip, its link is ended (a delivery or collection is done; anything else
/// skipped, with no word to the customer).
pub(crate) async fn on_proof(hc: &mut HookCtx<'_>, trip: &Doc, stop: &Doc, outcome: &str) -> Result<()> {
    let (Some(share), Some(row)) = (id(trip, "lmap_share"), id(stop, "id")) else { return Ok(()) };
    let input = json!({"id": share.to_string(), "params": {"ref": row.to_string(), "skipped": outcome == "Failed"}});
    match call(hc.kernel, hc.ctx, hc.tx, "maps.location_share.stop_done", input, Some(format!("stop:{share}:{row}"))).await {
        Err(e) if busy(&e) => Err(e),
        _ => Ok(()), // the link runs out by itself
    }
}

// ---------------------------------------------------------------- what Maps answered

pub struct Events;

#[async_trait]
impl EventSink for Events {
    fn name(&self) -> &'static str {
        "maps_answers"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if !matches!(ev.topic.as_str(), "maps.request.done" | "maps.plan.done" | "maps.share.eta_changed") {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("DayPlan").is_none() {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        match ev.topic.as_str() {
            "maps.request.done" => request_done(k, &ctx, &mut tx, &ev.payload).await?,
            "maps.plan.done" => plan_done(k, &ctx, &mut tx, &ev.payload).await?,
            _ => eta_changed(k, &ctx, &mut tx, &ev.payload).await?,
        }
        tx.commit().await?;
        Ok(())
    }
}

/// An address found, or a route drawn.
async fn request_done(k: &Kernel, ctx: &Ctx, tx: &mut Tx, p: &Value) -> Result<()> {
    let (Some(request), Some(subject)) = (uid(&p["request"]), uid(&p["subject_id"])) else { return Ok(()) };
    match p["subject_entity"].as_str() {
        Some("TripStop") => {
            let trip: Option<Uuid> = sqlx::query_scalar("select parent_id from e_trip__stops where tenant_id = $1 and id = $2")
                .bind(ctx.tenant)
                .bind(subject)
                .fetch_optional(&mut **tx)
                .await?;
            let Some(trip) = trip else { return Ok(()) };
            let doc = k.get_tx(ctx, tx, "Trip", trip, true).await?;
            let mut stops = rows(&doc, "stops");
            // Only the answer to what the stop is waiting for: a newer address wins.
            let Some(row) = stops.iter_mut().find(|r| id(r, "id") == Some(subject) && s(r, "lmap_geocode_request") == Some(request.to_string().as_str()))
            else {
                return Ok(());
            };
            let got = call(k, ctx, tx, "maps.map_request.read", json!({"id": request.to_string()}), None).await?;
            let first = got["result"]["results"].as_array().and_then(|a| a.first()).cloned();
            let located = match (got["status"].as_str(), first) {
                (Some("Done"), Some(f)) => match (f["lat"].as_f64(), f["lng"].as_f64()) {
                    (Some(la), Some(lo)) => {
                        row.insert("latitude".into(), json!(format!("{la:.6}")));
                        row.insert("longitude".into(), json!(format!("{lo:.6}")));
                        "Located"
                    }
                    _ => "Not Found",
                },
                (Some("Failed"), _) => "Failed",
                (Some("Queued"), _) => return Ok(()),
                _ => "Not Found",
            };
            row.insert("lmap_located".into(), json!(located));
            let stops: Vec<Value> = stops.into_iter().map(Value::Object).collect();
            k.update_tx(ctx, tx, "Trip", trip, obj(json!({"stops": stops})), None).await?;
        }
        Some("Trip") => {
            let doc = k.get_tx(ctx, tx, "Trip", subject, true).await?;
            if s(&doc, "lmap_route_request") != Some(request.to_string().as_str()) {
                return Ok(());
            }
            let got = call(k, ctx, tx, "maps.map_request.read", json!({"id": request.to_string()}), None).await?;
            if got["status"] != "Done" || got["source"] == "Estimate" {
                return Ok(());
            }
            let mut set = obj(json!({"lmap_shape": {"shapes": got["result"]["shapes"], "precision": got["result"]["precision"]}}));
            if status(&doc, "Planned") == "Planned"
                && let Some(m) = got["result"]["distance_m"].as_f64().and_then(Decimal::from_f64_retain)
            {
                set.insert("lmap_road_km".into(), json!((m / Decimal::from(1000)).round_dp(1).to_string()));
            }
            k.set_values_tx(ctx, tx, "Trip", subject, set).await?;
        }
        _ => {}
    }
    Ok(())
}

/// A plan solved, or not: copied onto the day plan, once.
async fn plan_done(k: &Kernel, ctx: &Ctx, tx: &mut Tx, p: &Value) -> Result<()> {
    if p["subject_entity"] != "DayPlan" {
        return Ok(());
    }
    let (Some(plan), Some(mine)) = (uid(&p["plan"]), uid(&p["subject_id"])) else { return Ok(()) };
    let held: Option<String> = sqlx::query_scalar("select status from e_day_plan where tenant_id = $1 and id = $2 for no key update")
        .bind(ctx.tenant)
        .bind(mine)
        .fetch_optional(&mut **tx)
        .await?;
    if held.as_deref() != Some("Queued") {
        return Ok(());
    }
    let got = call(k, ctx, tx, "maps.route_plan.read", json!({"id": plan.to_string()}), None).await?;
    let set = if got["status"] == "Done" {
        json!({"status": "Ready", "result": got["result"], "matrix": got["matrix_source"], "assigned": got["assigned"], "unassigned": got["unassigned"], "error": null})
    } else {
        let why = got["error"].as_str().unwrap_or("Maps could not plan it").chars().take(300).collect::<String>();
        json!({"status": "Failed", "error": why})
    };
    k.set_values_tx(ctx, tx, "DayPlan", mine, obj(set)).await?;
    Ok(())
}

/// An arrival moved: the stop shows it (through the trip's own save, so its record keeps the change).
async fn eta_changed(k: &Kernel, ctx: &Ctx, tx: &mut Tx, p: &Value) -> Result<()> {
    if p["subject_entity"] != "Trip" {
        return Ok(());
    }
    let (Some(trip), Some(stop), Some(eta)) = (uid(&p["subject_id"]), uid(&p["ref"]), p["eta"].as_str().and_then(|e| DateTime::parse_from_rfc3339(e).ok()))
    else {
        return Ok(());
    };
    let doc = k.get_tx(ctx, tx, "Trip", trip, true).await?;
    let mut stops = rows(&doc, "stops");
    let Some(row) = stops.iter_mut().find(|r| id(r, "id") == Some(stop)) else { return Ok(()) };
    let at = eta.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true);
    if s(row, "lmap_eta") == Some(at.as_str()) {
        return Ok(());
    }
    row.insert("lmap_eta".into(), json!(at));
    let stops: Vec<Value> = stops.into_iter().map(Value::Object).collect();
    k.update_tx(ctx, tx, "Trip", trip, obj(json!({"stops": stops})), None).await?;
    Ok(())
}
