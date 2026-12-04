//! Logistics with Maps (S6 L2), against a real PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; one suite on the database
//! at a time, the kit empties it): Maps itself booted beside Logistics and its connector `logistics_maps`, with a provider
//! stand-in for addresses and no router (road times are estimated, and say so). A stop found from its address; a trip and a
//! depot's day planned in windows within three capacities and applied all or nothing; a trip going out opens one share and
//! tells each customer once, with the link; a proof ends the stop's link; a trip priced by the roads when it has them; and
//! without the connector the order of the stops is as it was.

#[path = "common/fake.rs"]
mod fake;

use fake::Fake;
use ferrum_kernel::{Ctx, Doc, KernelSettings};
use ferrum_testkit::{Kit, Workspace, app, database, obj, refused, run, run_jobs, uid};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use uuid::Uuid;

static KIT: OnceCell<Kit> = OnceCell::const_new();

async fn kit() -> &'static Kit {
    KIT.get_or_init(|| async {
        let apps = [app!("erp", ferrum_app_erp), app!("maps", ferrum_app_maps), app!("logistics", ferrum_app_logistics)];
        let settings = KernelSettings { connection_hosts: vec!["127.0.0.1".into()], ..Default::default() };
        Kit::boot_with(&database("FERRUM_LOGISTICS_TEST_DATABASE_URL"), &apps, Vec::new(), settings).await
    })
    .await
}

struct World {
    kit: &'static Kit,
    ws: Workspace,
    desk: Ctx,
    slug: String,
}

async fn world(slug: &str, with_maps: bool) -> World {
    let kit = kit().await;
    let packages: &[&str] = if with_maps { &["logistics", "maps", "logistics_maps"] } else { &["logistics"] };
    let ws = kit.workspace(slug, packages, json!({"timezone": "UTC"})).await;
    let desk = ws.user(&format!("desk@{slug}.test"), &["Fleet Dispatcher"]).await;
    World { kit, ws, desk, slug: slug.into() }
}

fn photon(lat: f64, lng: f64) -> String {
    json!({"features": [{"geometry": {"coordinates": [lng, lat]}, "properties": {"name": "Cafe", "housenumber": "1", "street": "Airport Road", "city": "Bengaluru", "countrycode": "IN"}}]})
        .to_string()
}

impl World {
    async fn insert(&self, who: &Ctx, entity: &str, v: Value) -> Doc {
        self.kit.k.insert(who, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }

    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.kit.k.get(&self.ws.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }

    /// The shipped geocoder description, pointed at `fake`, saved and turned on, and chosen in the map's settings.
    async fn geocoder(&self, fake: &Fake) {
        let packages = ferrum_app_maps::packages().expect("packages");
        let maps = packages.iter().find(|p| p.name() == "maps").expect("maps");
        let mut d = maps.manifest.connections.iter().find(|c| c["name"] == "maps_photon").expect("shipped")["description"].clone();
        d["base"] = json!(fake.base());
        let input = serde_json::from_value(json!({"name": "maps_photon", "label": "Photon", "description": d, "enabled": true})).expect("a connection");
        self.kit.k.save_connection_def(&self.ws.admin, None, &input).await.expect("connection");
        self.insert(&self.ws.admin, "MapSettings", json!({"geocoder": "maps_photon"})).await;
    }

    /// Jobs, then the events they made, until nothing is left.
    async fn settle(&self) {
        for _ in 0..3 {
            run_jobs(&self.kit.k).await;
            self.ws.drain().await;
        }
    }

    async fn depot(&self) -> Uuid {
        uid(&self.insert(&self.desk, "Depot", json!({"depot_name": "North Hub", "latitude": "12.9700", "longitude": "77.5900"})).await)
    }

    async fn van(&self, depot: Uuid, name: &str, caps: Value) -> (Uuid, Uuid) {
        let mut v = json!({"registration": name.to_uppercase(), "capacity_kg": "800", "depot": depot.to_string(), "cost_per_km": "10.00"});
        v.as_object_mut().unwrap().extend(caps.as_object().cloned().unwrap_or_default());
        let van = uid(&self.insert(&self.desk, "Vehicle", v).await);
        let driver = json!({"full_name": name, "email": format!("{name}@{}.test", self.slug), "licence_number": "DL-1", "licence_expires_on": "2030-12-31"});
        (van, uid(&self.insert(&self.desk, "Driver", driver).await))
    }

    async fn customer(&self, name: &str) -> Uuid {
        let v = json!({"customer_name": name, "customer_type": "Company", "email": format!("{}@client.test", name.to_lowercase())});
        uid(&self.insert(&self.ws.admin, "Customer", v).await)
    }

    async fn trip(&self, depot: Uuid, fleet: (Uuid, Uuid), date: &str, stops: Vec<Value>) -> Uuid {
        let v = json!({"date": date, "depot": depot.to_string(), "vehicle": fleet.0.to_string(), "driver": fleet.1.to_string(), "stops": stops});
        uid(&self.insert(&self.desk, "Trip", v).await)
    }

    async fn act(&self, entity: &str, id: Uuid, action: &str, params: Value) -> ferrum_kernel::Result<Value> {
        self.kit.k.run_action(&self.desk, entity, id, action, params).await
    }

    /// A tracker that is on and last reported `minutes_ago` minutes ago.
    async fn tracker(&self, label: &str, minutes_ago: i64) -> Uuid {
        let t = uid(&self
            .insert(&self.ws.admin, "LocationTracker", json!({"label": label, "kind": "Telematics", "connection": "fleet-feed", "device_ref": label}))
            .await);
        let at = (chrono::Utc::now() - chrono::Duration::minutes(minutes_ago)).to_rfc3339();
        let mut tx = self.kit.k.db.tenant_tx(self.ws.tenant).await.unwrap();
        sqlx::query(
            "update e_location_tracker set sharing = 'On', sharing_until = now() + interval '8 hours', latest = $3::jsonb where tenant_id = $1 and id = $2",
        )
        .bind(self.ws.tenant)
        .bind(t)
        .bind(json!({"lat": 12.98, "lng": 77.6, "at": at}).to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        t
    }

    async fn sent(&self, template: &str, trip: Uuid, to: &str) -> i64 {
        let mut tx = self.kit.k.db.tenant_tx(self.ws.tenant).await.unwrap();
        let n = sqlx::query_scalar::<_, i64>(
            "select count(*) from message_send where tenant_id = $1 and template = $2 and record_id = $3 and lower(recipient) = $4",
        )
        .bind(self.ws.tenant)
        .bind(template)
        .bind(trip)
        .bind(to)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        n
    }

    /// Asks `action` of a plan and runs Maps until it answers: the day plan's id, ready or failed.
    async fn planned(&self, entity: &str, id: Uuid, action: &str, params: Value) -> (Uuid, Doc) {
        let made = self.act(entity, id, action, params).await.unwrap_or_else(|e| panic!("{action}: {e:?}"));
        let plan = uid(&made["plan"]);
        for _ in 0..5 {
            self.settle().await;
            let d = self.get("DayPlan", plan).await;
            if d["status"] != "Queued" {
                return (plan, d);
            }
        }
        panic!("the plan was not answered");
    }
}

fn stop(address: &str, la: f64, lo: f64, extra: Value) -> Value {
    let mut v = json!({"address": address, "latitude": format!("{la:.6}"), "longitude": format!("{lo:.6}"), "weight_kg": "10"});
    v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
    v
}

fn ids(trip: &Doc) -> Vec<String> {
    trip["stops"].as_array().unwrap().iter().map(|s| s["address"].as_str().unwrap().to_string()).collect()
}

#[test]
fn without_the_connector_order_the_stops_is_as_today() {
    run(async {
        let w = world("lm-plain", false).await;
        let hub = w.depot().await;
        let fleet = w.van(hub, "dan", json!({})).await;
        // Nearest first from the depot, by when the windows open: as before there was a map.
        let trip = w
            .trip(
                hub,
                fleet,
                "2026-11-20",
                vec![
                    stop("Far", 13.05, 77.70, json!({"window_from": "09:00"})),
                    stop("Near", 12.98, 77.60, json!({"window_from": "09:00"})),
                    stop("Early", 13.00, 77.65, json!({"window_from": "07:00"})),
                ],
            )
            .await;
        w.act("Trip", trip, "plan_route", Value::Null).await.expect("ordered");
        assert_eq!(ids(&w.get("Trip", trip).await), ["Early", "Near", "Far"]);
        // Nothing of the connector is there: no road plan to ask for, and no field of it on the trip.
        assert!(w.act("Trip", trip, "optimise", Value::Null).await.is_err(), "there is no road plan without Maps");
        let doc = w.get("Trip", trip).await;
        assert!(!doc.contains_key("lmap_share") && !doc["stops"][0].as_object().unwrap().contains_key("lmap_link"), "{doc:?}");
        // It goes out all the same, and its customers are told with no link.
        w.act("Trip", trip, "dispatch", Value::Null).await.expect("out");
    });
}

#[test]
fn stops_without_coordinates_are_geocoded() {
    run(async {
        let w = world("lm-geo", true).await;
        let fake = Fake::start(|_, _| (200, photon(13.05, 77.70))).await;
        w.geocoder(&fake).await;
        let hub = w.depot().await;
        let fleet = w.van(hub, "dan", json!({})).await;
        let no_place = |address: &str| json!({"address": address, "weight_kg": "10"});
        let trip = w.trip(hub, fleet, "2026-11-20", vec![no_place("Ana's Cafe, 1 Airport Road"), stop("Typed", 12.99, 77.61, json!({}))]).await;
        // The save never waits for Maps: the stop is asked for, and has no place yet.
        let first = w.get("Trip", trip).await;
        assert_eq!(first["stops"][0]["lmap_located"], "Pending");
        assert!(first["stops"][0]["latitude"].is_null() && first["stops"][1]["lmap_located"].is_null(), "a typed place is not asked for");
        w.settle().await;
        let found = w.get("Trip", trip).await;
        assert_eq!(found["stops"][0]["lmap_located"], "Located");
        let at = |k: &str| ferrum_testkit::dec(&found["stops"][0][k]);
        assert_eq!((at("latitude"), at("longitude")), (rust_decimal::Decimal::new(1305, 2), rust_decimal::Decimal::new(777, 1)));
        assert_eq!(ferrum_testkit::dec(&found["stops"][1]["latitude"]), rust_decimal::Decimal::new(1299, 2), "what a person typed stays");
        assert_eq!(fake.hits(), 1, "one question, for the one stop with no place");
        // Saved again as it is, nothing is asked again; a new address is.
        w.kit.k.update(&w.desk, "Trip", trip, obj(json!({"stops": found["stops"]})), None).await.expect("saved");
        w.settle().await;
        assert_eq!(fake.hits(), 1);
        let mut stops = found["stops"].as_array().unwrap().clone();
        stops[0]["address"] = json!("Ana's Cafe, 2 Airport Road");
        w.kit.k.update(&w.desk, "Trip", trip, obj(json!({"stops": stops})), None).await.expect("moved");
        w.settle().await;
        assert_eq!(fake.hits(), 2, "the new address is asked for");
        // With no geocoder chosen the answer is a failure, and the trip is saved all the same.
        let bare = world("lm-geo-none", true).await;
        let hub = bare.depot().await;
        let fleet = bare.van(hub, "dan", json!({})).await;
        let lost = bare.trip(hub, fleet, "2026-11-20", vec![no_place("Nowhere Lane")]).await;
        bare.settle().await;
        assert_eq!(bare.get("Trip", lost).await["stops"][0]["lmap_located"], "Failed");
    });
}

#[test]
fn optimise_orders_by_road_time_within_windows() {
    run(async {
        let w = world("lm-opt", true).await;
        let hub = w.depot().await;
        let fleet = w.van(hub, "dan", json!({})).await;
        // The later window is nearest and typed first: only a plan puts the earlier one first.
        let trip = w
            .trip(
                hub,
                fleet,
                "2026-11-20",
                vec![
                    stop("Afternoon", 12.98, 77.60, json!({"window_from": "14:00", "window_to": "16:00"})),
                    stop("Morning", 13.02, 77.66, json!({"window_from": "09:00", "window_to": "11:00"})),
                    stop("Anytime", 13.00, 77.63, json!({})),
                ],
            )
            .await;
        let (plan, ready) = w.planned("Trip", trip, "optimise", Value::Null).await;
        assert_eq!((ready["status"].as_str(), ready["matrix"].as_str()), (Some("Ready"), Some("Estimate")), "no router: estimated, and it says so: {ready:?}");
        w.act("DayPlan", plan, "apply_plan", Value::Null).await.expect("applied");
        let done = w.get("Trip", trip).await;
        let order = ids(&done);
        let at = |a: &str| order.iter().position(|x| x == a).unwrap();
        assert!(at("Morning") < at("Afternoon"), "{order:?}");
        for s in done["stops"].as_array().unwrap() {
            let arrive = chrono::DateTime::parse_from_rfc3339(s["lmap_planned_arrival"].as_str().expect("a planned arrival")).unwrap();
            let (from, to) = (s["window_from"].as_str(), s["window_to"].as_str());
            let hhmm = arrive.format("%H:%M").to_string();
            assert!(from.is_none_or(|f| hhmm.as_str() >= f) && to.is_none_or(|t| hhmm.as_str() <= t), "{} arrives {hhmm}", s["address"]);
        }
        assert_eq!(done["lmap_plan"], json!(plan.to_string()));
        assert!(done["lmap_road_km"].is_null(), "an estimate never prices a trip");
        assert_eq!(w.get("DayPlan", plan).await["status"], "Applied");
        assert!(w.act("DayPlan", plan, "apply_plan", Value::Null).await.is_err(), "a plan is applied once");
    });
}

fn load(i: usize) -> Value {
    json!({"weight_kg": "60", "volume_m3": "1.0", "pallets": 1, "window_from": "09:00", "window_to": "17:00", "address": format!("Stop {i}")})
}

#[test]
fn plan_day_moves_stops_between_planned_trips_within_three_capacities() {
    run(async {
        let w = world("lm-day", true).await;
        let hub = w.depot().await;
        let caps = json!({"capacity_kg": "130", "capacity_m3": "2.5", "capacity_pallets": 2});
        let (a, b) = (w.van(hub, "ann", caps.clone()).await, w.van(hub, "bob", caps).await);
        let at = |i: usize| (12.98 + 0.004 * i as f64, 77.60 + 0.004 * i as f64);
        // Three stops on the first trip, which no vehicle of ours carries (two at most); the second trip has one more.
        let first = w.trip(hub, a, "2026-11-20", (0..3).map(|i| stop(&format!("Stop {i}"), at(i).0, at(i).1, load(i))).collect()).await;
        let second = w.trip(hub, b, "2026-11-20", vec![stop("Stop 3", at(3).0, at(3).1, load(3))]).await;
        let (plan, ready) = w.planned("Depot", hub, "plan_day", json!({"date": "2026-11-20"})).await;
        assert_eq!(ready["status"], "Ready", "{ready:?}");
        let moved = w.act("DayPlan", plan, "apply_plan", Value::Null).await.expect("applied");
        assert_eq!(moved["trips"], 2);
        let (t1, t2) = (w.get("Trip", first).await, w.get("Trip", second).await);
        // Every stop is on one trip, once, and no trip is over any of its three limits.
        let mut all: Vec<String> = ids(&t1).into_iter().chain(ids(&t2)).collect();
        all.sort();
        assert_eq!(all, (0..4).map(|i| format!("Stop {i}")).collect::<Vec<_>>(), "assigned {}, left out {}", ready["assigned"], ready["unassigned"]);
        for t in [&t1, &t2] {
            let (kg, m3, pallets) = (
                t["total_weight"].as_str().unwrap().parse::<f64>().unwrap(),
                t["total_volume_m3"].as_str().unwrap().parse::<f64>().unwrap(),
                t["total_pallets"].as_i64().unwrap(),
            );
            assert!(kg <= 130.0 && m3 <= 2.5 && pallets <= 2, "{kg} kg, {m3} m3, {pallets} pallets");
        }
        assert!(moved["moved"].as_i64().unwrap() >= 1, "the first trip gave a stop away: {moved}");
        // Each trip can now go out: the vehicle carries what the plan gave it.
        w.act("Trip", first, "dispatch", Value::Null).await.expect("the first goes out");
    });
}

#[test]
fn apply_plan_rolls_back_whole_when_the_day_changed() {
    run(async {
        let w = world("lm-roll", true).await;
        let hub = w.depot().await;
        let (a, b) = (w.van(hub, "ann", json!({})).await, w.van(hub, "bob", json!({})).await);
        let first = w.trip(hub, a, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({})), stop("Two", 12.99, 77.61, json!({}))]).await;
        let second = w.trip(hub, b, "2026-11-20", vec![stop("Three", 13.00, 77.62, json!({}))]).await;
        let (plan, ready) = w.planned("Depot", hub, "plan_day", json!({"date": "2026-11-20"})).await;
        assert_eq!(ready["status"], "Ready");
        let (before1, before2) = (w.get("Trip", first).await, w.get("Trip", second).await);
        // Someone adds a stop to the second trip after the plan was made.
        let mut stops = before2["stops"].as_array().unwrap().clone();
        stops.push(stop("Four", 13.01, 77.63, json!({})));
        w.kit.k.update(&w.desk, "Trip", second, obj(json!({"stops": stops})), None).await.expect("changed");
        refused(w.act("DayPlan", plan, "apply_plan", Value::Null).await, "invalid", "changed");
        // Nothing moved, on either trip, and the plan waits to be made again.
        assert_eq!(ids(&w.get("Trip", first).await), ids(&before1));
        assert_eq!(ids(&w.get("Trip", second).await), ["Three", "Four"]);
        assert_eq!(w.get("DayPlan", plan).await["status"], "Ready");
    });
}

#[test]
fn apply_refuses_a_dispatched_trip() {
    run(async {
        let w = world("lm-out", true).await;
        let hub = w.depot().await;
        let (a, b) = (w.van(hub, "ann", json!({})).await, w.van(hub, "bob", json!({})).await);
        let first = w.trip(hub, a, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        w.trip(hub, b, "2026-11-20", vec![stop("Two", 12.99, 77.61, json!({}))]).await;
        let (plan, _) = w.planned("Depot", hub, "plan_day", json!({"date": "2026-11-20"})).await;
        w.act("Trip", first, "dispatch", Value::Null).await.expect("out");
        refused(w.act("DayPlan", plan, "apply_plan", Value::Null).await, "invalid", "dispatched");
        assert_eq!(w.get("DayPlan", plan).await["status"], "Ready");
        // A trip already out has nothing to order.
        assert!(w.act("Trip", first, "optimise", Value::Null).await.is_err());
    });
}

/// A trip of two stops (two customers) with a unit that is on, gone out.
async fn out_with_two(w: &World, day: &str, follow: bool) -> (Uuid, Uuid, [String; 2]) {
    let hub = w.depot().await;
    if !follow {
        w.kit.k.update(&w.desk, "Depot", hub, obj(json!({"lmap_notify_customers": false})), None).await.expect("off");
    }
    let fleet = w.van(hub, "dan", json!({})).await;
    let (ana, ben) = (w.customer("Ana").await, w.customer("Ben").await);
    let unit = w.tracker("unit", 1).await;
    w.kit.k.update(&w.desk, "Vehicle", fleet.0, obj(json!({"lmap_tracker": unit.to_string()})), None).await.expect("unit named");
    let trip = w
        .trip(
            hub,
            fleet,
            day,
            vec![
                stop("1 Airport Road", 12.98, 77.60, json!({"customer": ana.to_string(), "window_from": "09:00", "window_to": "11:00"})),
                stop("2 Airport Road", 13.00, 77.63, json!({"customer": ben.to_string(), "window_from": "12:00", "window_to": "14:00"})),
            ],
        )
        .await;
    w.act("Trip", trip, "dispatch", Value::Null).await.expect("out");
    (trip, unit, ["ana@client.test".into(), "ben@client.test".into()])
}

#[test]
fn dispatch_opens_one_share_and_emails_each_stop_once() {
    run(async {
        let w = world("lm-share", true).await;
        let (trip, unit, who) = out_with_two(&w, "2026-11-20", true).await;
        let doc = w.get("Trip", trip).await;
        let share = uid(&doc["lmap_share"]);
        let s = w.get("LocationShare", share).await;
        assert_eq!((s["status"].as_str(), s["subject_entity"].as_str(), uid(&s["tracker"])), (Some("Active"), Some("Trip"), unit));
        assert_eq!(s["stops"].as_array().unwrap().len(), 2);
        for (i, row) in doc["stops"].as_array().unwrap().iter().enumerate() {
            let link = row["lmap_link"].as_str().expect("each stop has its link");
            assert!(link.contains("/maps/s/"), "{link}");
            assert_eq!(w.sent("logistics.out_for_delivery", trip, &who[i]).await, 1, "told once: {}", who[i]);
        }
        // Each stop was told once and keeps when; the message's words are the platform's to render (the link is a value
        // of the template, `tell` in src/notify.rs), so what is checked here is that the link was there to be given.
        for row in doc["stops"].as_array().unwrap() {
            assert!(row["told_out_at"].is_string() && row["lmap_link"].is_string(), "{row}");
        }
        // A customer's link is a dispatcher's: a driver reads the trip and its stops without it.
        let dan = w.ws.user("dan@lm-share.test", &["Driver"]).await;
        let seen = w.kit.k.get(&dan, "Trip", trip, false).await.expect("a driver reads the trip they drive");
        assert!(seen["stops"][0]["lmap_link"].is_null() && seen["stops"][0]["address"].is_string(), "{:?}", seen["stops"][0]);
        let desk = w.kit.k.get(&w.desk, "Trip", trip, false).await.expect("a dispatcher reads it");
        assert!(desk["stops"][0]["lmap_link"].is_string(), "the dispatcher has the link");
        // One share a trip: the engine's key makes asking again the same share.
        let mut tx = w.kit.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        let shares: i64 = sqlx::query_scalar("select count(*) from e_location_share where tenant_id = $1 and subject_id = $2")
            .bind(w.ws.tenant)
            .bind(trip.to_string())
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(shares, 1);
        // A depot may leave its customers without a link: the trip goes out all the same, and tells them with the window.
        let plain = world("lm-share-off", true).await;
        let (second, _, who) = out_with_two(&plain, "2026-11-21", false).await;
        let none = plain.get("Trip", second).await;
        assert!(none["lmap_share"].is_null() && none["stops"][0]["lmap_link"].is_null());
        assert_eq!(plain.sent("logistics.out_for_delivery", second, &who[0]).await, 1);
    });
}

#[test]
fn a_delivered_proof_emails_once_and_ends_the_stop() {
    run(async {
        let w = world("lm-done", true).await;
        let (trip, _, who) = out_with_two(&w, "2026-11-20", true).await;
        let share = uid(&w.get("Trip", trip).await["lmap_share"]);
        let proof = json!({"stop": 1, "outcome": "Delivered", "received_by": "Ana", "photo": "/files/door.jpg"});
        w.act("Trip", trip, "record_proof", proof.clone()).await.expect("delivered");
        assert_eq!(w.sent("logistics.delivered", trip, &who[0]).await, 1);
        let s = w.get("LocationShare", share).await;
        assert_eq!((s["stops"][0]["state"].as_str(), s["stops"][1]["state"].as_str(), s["status"].as_str()), (Some("Done"), Some("Pending"), Some("Active")));
        // The same stop cannot be proved twice, so no second word goes out; the last stop ends the share.
        refused(w.act("Trip", trip, "record_proof", proof).await, "invalid", "delivered already");
        assert_eq!(w.sent("logistics.delivered", trip, &who[0]).await, 1);
        w.act("Trip", trip, "record_proof", json!({"stop": 2, "outcome": "Delivered", "received_by": "Ben", "photo": "/files/door.jpg"}))
            .await
            .expect("delivered");
        assert_eq!(w.get("LocationShare", share).await["status"], "Ended");
        assert_eq!(w.sent("logistics.delivered", trip, &who[1]).await, 1);
    });
}

#[test]
fn a_refused_proof_skips_the_stop_without_email() {
    run(async {
        let w = world("lm-refused", true).await;
        let (trip, _, who) = out_with_two(&w, "2026-11-20", true).await;
        let share = uid(&w.get("Trip", trip).await["lmap_share"]);
        w.act("Trip", trip, "record_proof", json!({"stop": 1, "outcome": "Refused", "note": "no one would sign"})).await.expect("recorded");
        assert_eq!(w.sent("logistics.delivered", trip, &who[0]).await, 0, "a person calls, no email says it was delivered");
        let s = w.get("LocationShare", share).await;
        assert_eq!(s["stops"][0]["state"], "Skipped");
        assert_eq!(w.get("Trip", trip).await["stops"][0]["status"], "Failed");
    });
}

#[test]
fn road_km_prices_the_completed_trip() {
    run(async {
        let w = world("lm-km", true).await;
        let hub = w.depot().await;
        let (a, b) = (w.van(hub, "ann", json!({})).await, w.van(hub, "bob", json!({})).await);
        let by_road = w.trip(hub, a, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        let straight = w.trip(hub, b, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        // The road distance is what a router's answer leaves on the trip (Maps' tests prove the router's side).
        let mut tx = w.kit.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("update e_trip set lmap_road_km = 25.5 where tenant_id = $1 and id = $2").bind(w.ws.tenant).bind(by_road).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        for t in [by_road, straight] {
            w.act("Trip", t, "dispatch", Value::Null).await.expect("out");
            w.act("Trip", t, "record_proof", json!({"stop": 1, "outcome": "Not Home"})).await.expect("proved");
            w.act("Trip", t, "complete", Value::Null).await.expect("completed");
        }
        let (road, line) = (w.get("Trip", by_road).await, w.get("Trip", straight).await);
        assert_eq!(ferrum_testkit::dec(&road["cost"]), rust_decimal::Decimal::from(255), "25.5 km at 10.00");
        let km: f64 = line["distance_km"].as_str().unwrap().parse().unwrap();
        assert_eq!(
            line["cost"].as_str().unwrap().parse::<f64>().unwrap(),
            (km * 10.0 * 100.0).round() / 100.0,
            "no road distance: the straight line, as before"
        );
    });
}

#[test]
fn the_fresher_of_driver_and_unit_is_the_trip_position() {
    run(async {
        let w = world("lm-fresh", true).await;
        let hub = w.depot().await;
        let (a, b, c) = (w.van(hub, "ann", json!({})).await, w.van(hub, "bob", json!({})).await, w.van(hub, "cat", json!({})).await);
        let (phone, unit) = (w.tracker("phone", 6).await, w.tracker("unit", 1).await);
        let gone = w.tracker("gone", 1).await;
        let name = |v: Uuid, d: Uuid, p: Uuid, u: Uuid| {
            let w = &w;
            async move {
                w.kit.k.update(&w.desk, "Driver", d, obj(json!({"lmap_tracker": p.to_string()})), None).await.expect("phone named");
                w.kit.k.update(&w.desk, "Vehicle", v, obj(json!({"lmap_tracker": u.to_string()})), None).await.expect("unit named");
            }
        };
        let share_of = |trip: Uuid| {
            let w = &w;
            async move {
                w.act("Trip", trip, "dispatch", Value::Null).await.expect("out");
                uid(&w.get("LocationShare", uid(&w.get("Trip", trip).await["lmap_share"])).await["tracker"])
            }
        };
        // The unit reported a minute ago, the phone six: the unit.
        name(a.0, a.1, phone, unit).await;
        let t1 = w.trip(hub, a, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        assert_eq!(share_of(t1).await, unit);
        // The phone is the fresher once the unit is older.
        let (old_unit, new_phone) = (w.tracker("old unit", 30).await, w.tracker("new phone", 2).await);
        name(b.0, b.1, new_phone, old_unit).await;
        let t2 = w.trip(hub, b, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        assert_eq!(share_of(t2).await, new_phone);
        // One that is off is not followed, however fresh: the other is.
        let mut tx = w.kit.k.db.tenant_tx(w.ws.tenant).await.unwrap();
        sqlx::query("update e_location_tracker set sharing = 'Off' where tenant_id = $1 and id = $2")
            .bind(w.ws.tenant)
            .bind(gone)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let far_phone = w.tracker("far phone", 20).await;
        name(c.0, c.1, far_phone, gone).await;
        let t3 = w.trip(hub, c, "2026-11-20", vec![stop("One", 12.98, 77.60, json!({}))]).await;
        assert_eq!(share_of(t3).await, far_phone);
    });
}
