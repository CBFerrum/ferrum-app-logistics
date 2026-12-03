//! A stop's proof is one declared operation (logistics-2), `logistics.trip.record_proof`, against a real
//! PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; reset first): the operation says what it does to the
//! stop and to stock; a collection puts its goods back in stock once; a proof sent twice under one key is
//! one; two proofs for one stop at the same moment keep one; a proof cannot be made any other way; only a
//! dispatcher or the trip's driver records it; and a trip that is not out says so.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Value) -> Uuid {
    v.as_str().unwrap_or_else(|| panic!("not an id: {v}")).parse().unwrap()
}

fn dec(v: &Value) -> f64 {
    v.as_str().map(|s| s.parse().unwrap()).or_else(|| v.as_f64()).unwrap_or_else(|| panic!("not a number: {v}"))
}

const RECORD: &str = "logistics.trip.record_proof";

#[test]
fn a_stops_proof_is_one_operation() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

struct W {
    k: std::sync::Arc<Kernel>,
    admin: Ctx,
    pool: sqlx::PgPool,
    tenant: Uuid,
}

impl W {
    /// What the other backends of this database are doing, for a failure to say.
    async fn activity(&self) -> String {
        let rows: Vec<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
            "select state, wait_event_type, wait_event, left(query, 110) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid() and state <> 'idle'",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        format!("{rows:?}")
    }

    async fn insert(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        self.k.insert(ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }
    async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }
    async fn proofs(&self, trip: Uuid) -> usize {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&json!({"trip": trip.to_string()})).unwrap(), limit: Some(50), ..Default::default() };
        self.k.list(&self.admin, "ProofOfDelivery", &q).await.unwrap().rows.len()
    }
    async fn stop_status(&self, trip: Uuid, n: i64) -> String {
        let trip = self.get("Trip", trip).await;
        let stop = trip["stops"].as_array().unwrap().iter().find(|s| s["sequence"].as_i64() == Some(n)).unwrap().clone();
        stop["status"].as_str().unwrap().to_string()
    }
    async fn in_stock(&self, item: Uuid, warehouse: Uuid) -> String {
        // Row-level security: a workspace's rows are seen inside its own transaction.
        let mut tx = self.k.db.tenant_tx(self.tenant).await.unwrap();
        let qty: Option<rust_decimal::Decimal> =
            sqlx::query_scalar("select qty from stock_balance where tenant_id = $1 and item_id = $2 and warehouse_id = $3")
                .bind(self.tenant)
                .bind(item)
                .bind(warehouse)
                .fetch_optional(&mut *tx)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        qty.unwrap_or_default().normalize().to_string()
    }
    fn record(&self, who: &Ctx, trip: Uuid, params: Value) -> impl std::future::Future<Output = Result<Value, Error>> {
        let (k, who) = (self.k.clone(), who.clone());
        async move { k.run_action(&who, "Trip", trip, "record_proof", params).await }
    }
}

async fn scenario() {
    let url = std::env::var("FERRUM_LOGISTICS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_logistics_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 16, ..Default::default() }).await.expect("connect");
    let pool = db.pool.clone();
    sqlx::raw_sql("drop schema if exists public cascade; create schema public;").execute(&pool).await.expect("reset");
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    packages.extend(ferrum_app_logistics::packages().expect("app packages").into_iter().filter(|p| p.name() != "logistics_maps"));
    let catalog = Catalog::from_packages(packages).expect("catalog");
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("erp", &[], ferrum_app_erp::register);
    hooks.app("logistics", &[], ferrum_app_logistics::register);
    hooks.own("logistics", &["logistics".to_string()]);
    let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
    ferrum_domain::maintenance(&k).await.expect("partitions");
    let tenant = k
        .create_tenant(NewTenant {
            slug: "proofs".into(),
            name: "Proof Freight".into(),
            admin_email: "admin@proofs.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["logistics".into()],
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
        })
        .await
        .expect("tenant");
    let session = k.login("proofs", "admin@proofs.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let w = W { k: k.clone(), admin: admin.clone(), pool, tenant };
    let user = |email: &'static str, role: &'static str| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let id = k.create_user(&admin, email, email, Some("Correct-Horse-9"), &[role.to_string()], false).await.expect("user");
            let s = k.login("proofs", email, "Correct-Horse-9").await.expect("login");
            k.load_ctx(tenant, id, Some(s.token_version), "it".into()).await.expect("ctx")
        }
    };
    let dispatcher = user("desk@proofs.test", "Fleet Dispatcher").await;
    let dan = user("dan@proofs.test", "Driver").await;
    let eve = user("eve@proofs.test", "Driver").await;

    // ───────────── stock, a customer, a delivery note out and a return note waiting ─────────────
    let find = |entity: &'static str, filters: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(10), ..Default::default() };
            k.list(&admin, entity, &q).await.unwrap().rows[0].clone()
        }
    };
    let inr = find("Currency", json!({"code": "INR"})).await;
    let company = uid(&w.insert(&admin, "Company", json!({"company_name": "Proof Freight", "abbr": "PF", "default_currency": inr["id"]})).await["id"]);
    let products = find("ItemGroup", json!({"group_name": "Products"})).await;
    let nos = find("Uom", json!({"uom_name": "Nos"})).await;
    let tile =
        uid(&w.insert(&admin, "Item", json!({"item_code": "TILE", "item_name": "Tile", "item_group": products["id"], "stock_uom": nos["id"]})).await["id"]);
    let stores = uid(&find("Warehouse", json!({"warehouse_name": "Stores", "company": company.to_string()})).await["id"]);
    let receipt = uid(&w
        .insert(
            &admin,
            "StockEntry",
            json!({"company": company.to_string(), "purpose": "Material Receipt", "items": [{"item": tile.to_string(), "qty": "10", "basic_rate": "100", "target_warehouse": stores.to_string()}]}),
        )
        .await["id"]);
    k.submit(&admin, "StockEntry", receipt, None).await.expect("ten tiles in stock");
    let customer = uid(&w.insert(&admin, "Customer", json!({"customer_name": "Ana's Cafe", "customer_type": "Company"})).await["id"]);
    let note = |extra: Value| {
        let mut v = json!({"company": company.to_string(), "customer": customer.to_string(), "set_warehouse": stores.to_string()});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        v
    };
    let delivery = uid(&w.insert(&admin, "DeliveryNote", note(json!({"items": [{"item": tile.to_string(), "qty": "3", "rate": "500"}]}))).await["id"]);
    k.submit(&admin, "DeliveryNote", delivery, None).await.expect("three tiles out");
    let back = uid(&w
        .insert(
            &admin,
            "DeliveryNote",
            note(json!({"is_return": true, "return_against": delivery.to_string(), "items": [{"item": tile.to_string(), "qty": "1"}]})),
        )
        .await["id"]);
    assert_eq!(w.in_stock(tile, stores).await, "7", "ten in, three out");

    // ───────────── the fleet and two trips ─────────────
    let hub = uid(&w.insert(&dispatcher, "Depot", json!({"depot_name": "North Hub", "latitude": "12.9700", "longitude": "77.5900"})).await["id"]);
    let van = uid(&w.insert(&dispatcher, "Vehicle", json!({"registration": "VAN-1", "capacity_kg": "800", "depot": hub.to_string()})).await["id"]);
    let van2 = uid(&w.insert(&dispatcher, "Vehicle", json!({"registration": "VAN-2", "capacity_kg": "800", "depot": hub.to_string()})).await["id"]);
    let driver = |name: &str, email: &str| json!({"full_name": name, "email": email, "licence_number": format!("DL-{name}"), "licence_expires_on": "2030-12-31", "status": "Active"});
    let dan_d = uid(&w.insert(&dispatcher, "Driver", driver("Dan", "dan@proofs.test")).await["id"]);
    let eve_d = uid(&w.insert(&dispatcher, "Driver", driver("Eve", "eve@proofs.test")).await["id"]);
    let stop = |address: &str, extra: Value| {
        let mut v = json!({"address": address, "weight_kg": "5"});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        v
    };
    let trip = |vehicle: Uuid, driver: Uuid, stops: Value| json!({"date": "2026-11-10", "depot": hub.to_string(), "vehicle": vehicle.to_string(), "driver": driver.to_string(), "stops": stops});
    let planned = uid(&w.insert(&dispatcher, "Trip", trip(van2, eve_d, json!([stop("Planned stop", json!({}))]))).await["id"]);
    let out = uid(&w
        .insert(
            &dispatcher,
            "Trip",
            trip(
                van,
                dan_d,
                json!([
                    stop("Ana's Cafe, 1 Airport Road", json!({"kind": "Collection", "return_note": back.to_string()})),
                    stop("Two", json!({})),
                    stop("Three", json!({})),
                    stop("Four", json!({})),
                    stop("Five", json!({}))
                ]),
            ),
        )
        .await["id"]);
    k.run_action(&dispatcher, "Trip", out, "dispatch", Value::Null).await.expect("out");
    let photo = json!({"photo": "/files/door.jpg", "received_by": "Ana"});
    let with = |stop: i64, outcome: &str, extra: Value| {
        let mut v = json!({"stop": stop, "outcome": outcome});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        v
    };

    // the_operation_says_what_it_does
    let c = k.capability(&admin, RECORD).expect("the operation is declared");
    assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("transactional_action"));
    assert!(c.completion.to_lowercase().contains("stock"), "it says what happens to stock: {}", c.completion);
    assert!(c.output["properties"]["status"].is_object() && c.output["properties"]["return_note"].is_object(), "{}", c.output);

    // a_proof_cannot_be_created_directly
    let direct = json!({"trip": out.to_string(), "stop": 2, "outcome": "Not Home"});
    for (who, name) in [(&dispatcher, "a dispatcher"), (&admin, "an administrator"), (&dan, "the driver")] {
        let r = k.insert(who, "ProofOfDelivery", obj(direct.clone())).await;
        assert!(matches!(r, Err(Error::Forbidden(_))), "{name} may not create a proof: {r:?}");
    }
    assert_eq!((w.proofs(out).await, w.stop_status(out, 2).await.as_str()), (0, "Pending"), "no proof, no stop changed");

    // a_trip_not_out_says_so
    let r = w.record(&dispatcher, planned, with(1, "Not Home", json!({}))).await;
    assert!(format!("{r:?}").contains("The trip is not out: dispatch it first"), "the condition's words: {r:?}");

    // another_driver_is_refused
    let r = w.record(&eve, out, with(2, "Delivered", photo.clone())).await;
    assert!(matches!(&r, Err(Error::Forbidden(m)) if m.contains("only the trip's driver")), "{r:?}");
    assert_eq!((w.proofs(out).await, w.stop_status(out, 2).await.as_str()), (0, "Pending"));

    // a_collection_puts_goods_back_once (and the hook's rules still hold through the operation)
    let r = w.record(&dan, out, with(1, "Collected", json!({"received_by": "Ana"}))).await;
    assert!(format!("{r:?}").contains("signature or a photo"), "{r:?}");
    assert_eq!(w.in_stock(tile, stores).await, "7", "a refused proof moves no stock");
    let done = w.record(&dan, out, with(1, "Collected", photo.clone())).await.expect("collected");
    assert_eq!((done["status"].as_str(), done["stop"].as_i64()), (Some("Collected"), Some(1)));
    assert_eq!(done["return_note"], json!(back.to_string()), "it names the note it submitted");
    assert_eq!(w.get("DeliveryNote", back).await["docstatus"].as_i64(), Some(1), "the return note is submitted");
    assert_eq!(w.in_stock(tile, stores).await, "8", "one tile back in stock, once");
    let again = w.record(&dan, out, with(1, "Collected", photo.clone())).await;
    assert!(format!("{again:?}").contains("collected already"), "a collected stop takes no second proof: {again:?}");
    assert_eq!(w.in_stock(tile, stores).await, "8");

    // a_proof_sent_twice_under_one_key_is_one
    let send = |who: &Ctx, key: &str| {
        let (k, who) = (k.clone(), who.clone());
        let inv = Invocation::new(RECORD, json!({"id": out.to_string(), "params": with(2, "Delivered", photo.clone())})).key(key);
        async move { k.invoke(&who, inv).await }
    };
    let first = send(&dan, "p1").await.expect("recorded");
    let second = send(&dan, "p1").await.expect("repeated");
    assert!(!first.repeated && second.repeated, "the same key answers what was done");
    // A repeat answers with the record the first one made (the handle in its answer), as the gate gives it.
    assert_eq!(first.result["id"], second.result["id"]);
    assert_eq!(w.proofs(out).await, 2, "the collection's and this one: no third");

    // two_proofs_for_one_stop_at_once_keep_one: hold the trip's row, wait until both are seen blocked behind it
    let mut hold = w.k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("select id from e_trip where tenant_id = $1 and id = $2 for update").bind(tenant).bind(out).fetch_one(&mut *hold).await.unwrap();
    let racers: Vec<_> = ["r1", "r2"]
        .into_iter()
        .map(|key| {
            let (k, dan) = (k.clone(), dan.clone());
            let inv = Invocation::new(RECORD, json!({"id": out.to_string(), "params": with(3, "Delivered", photo.clone())})).key(key);
            tokio::spawn(async move { k.invoke(&dan, inv).await })
        })
        .collect();
    let mut waited = 0;
    loop {
        let blocked: i64 =
            sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and cardinality(pg_blocking_pids(pid)) > 0")
                .fetch_one(&w.pool)
                .await
                .unwrap();
        if blocked >= 2 {
            break;
        }
        waited += 1;
        if waited >= 600 || racers.iter().any(|r| r.is_finished()) {
            let early = racers.iter().filter(|r| r.is_finished()).count();
            panic!("the two proofs never queued behind the trip's row ({early} finished early): {}", w.activity().await);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    hold.commit().await.unwrap();
    let mut won = 0;
    let mut told = vec![];
    for r in racers {
        match r.await.unwrap() {
            Ok(_) => won += 1,
            Err(e) => told.push(format!("{e:?}")),
        }
    }
    assert!(won == 1 && told.len() == 1 && told[0].contains("delivered already"), "one proof kept, the other refused: won {won}, {told:?}");
    assert_eq!(w.proofs(out).await, 3);

    // erasing_a_driver_empties_the_positions_of_their_proofs: where the phone was goes with the driver, the proof stays
    k.run_action(&dispatcher, "Trip", planned, "dispatch", Value::Null).await.expect("Eve's trip is out");
    w.record(&dan, out, with(4, "Delivered", json!({"photo": "/files/door.jpg", "received_by": "Ana", "latitude": "13.05", "longitude": "77.7"})))
        .await
        .expect("Dan's proof with a position");
    w.record(&eve, planned, with(1, "Delivered", json!({"photo": "/files/door.jpg", "received_by": "Bo", "latitude": "12.9", "longitude": "77.6"})))
        .await
        .expect("Eve's proof with a position");
    let of = |trip: Uuid, stop: i64| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let q = ListQuery {
                filters: ferrum_kernel::query::parse_filters(&json!({"trip": trip.to_string(), "stop": stop})).unwrap(),
                limit: Some(5),
                ..Default::default()
            };
            k.list(&admin, "ProofOfDelivery", &q).await.unwrap().rows[0].clone()
        }
    };
    let (dans, eves) = (of(out, 4).await, of(planned, 1).await);
    assert_eq!((dec(&dans["latitude"]), dec(&dans["longitude"])), (13.05, 77.7));
    k.erase_personal_data(&admin, "dan@proofs.test", "asked to be forgotten").await.expect("Dan erased");
    let after = of(out, 4).await;
    assert!(after["latitude"].is_null() && after["longitude"].is_null(), "Dan's phone is no longer placed: {after:?}");
    assert_eq!(
        (&after["outcome"], &after["happened_at"], &after["received_by"]),
        (&dans["outcome"], &dans["happened_at"], &dans["received_by"]),
        "what happened stays as recorded"
    );
    let eves_after = of(planned, 1).await;
    assert_eq!(
        (dec(&eves_after["latitude"]), dec(&eves_after["longitude"])),
        (dec(&eves["latitude"]), dec(&eves["longitude"])),
        "another driver's proof keeps its position"
    );
}
