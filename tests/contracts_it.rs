//! What each of Logistics' actions promises (logistics-1), against a real PostgreSQL
//! (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; reset first): every visible action is a capability with an
//! effect, a result shape and a completion that says what "done" means; a change repeated under one key
//! is done once; a change without a key, or by someone without the right, is refused and changes nothing.

use ferrum_kernel::capability::Invocation;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, Error, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use uuid::Uuid;

fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

fn uid(v: &Value) -> Uuid {
    v.as_str().unwrap_or_else(|| panic!("not an id: {v}")).parse().unwrap()
}

const ACTIONS: [&str; 8] = [
    "logistics.vehicle.serviced",
    "logistics.trip.plan_route",
    "logistics.trip.record_weight",
    "logistics.trip.dispatch",
    "logistics.trip.complete",
    "logistics.trip.cancel_trip",
    "logistics.trip.record_proof",
    "logistics.trip.post_cost",
];

#[test]
fn what_each_action_promises() {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario()).await.unwrap() });
}

async fn scenario() {
    let url = std::env::var("FERRUM_LOGISTICS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_logistics_test".into());
    let db = Db::connect(DbConfig { url, max_connections: 16, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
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
            slug: "promise".into(),
            name: "Promise Freight".into(),
            admin_email: "admin@promise.test".into(),
            admin_password: "Correct-Horse-9".into(),
            admin_name: None,
            packages: vec!["logistics".into()],
            settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
        })
        .await
        .expect("tenant");
    let session = k.login("promise", "admin@promise.test", "Correct-Horse-9").await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let user = |email: &'static str, role: &'static str| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let id = k.create_user(&admin, email, email, Some("Correct-Horse-9"), &[role.to_string()], false).await.expect("user");
            let s = k.login("promise", email, "Correct-Horse-9").await.expect("login");
            k.load_ctx(tenant, id, Some(s.token_version), "it".into()).await.expect("ctx")
        }
    };
    let dispatcher: Ctx = user("desk@promise.test", "Fleet Dispatcher").await;
    let dan: Ctx = user("dan@promise.test", "Driver").await;

    // A vehicle needs no ERP record.
    let van = uid(&k.insert(&dispatcher, "Vehicle", obj(json!({"registration": "KA01", "capacity_kg": "800"}))).await.expect("a van")["id"]);
    let serviced = |ctx: &Ctx, key: Option<&str>, km: i64| {
        let mut inv = Invocation::new("logistics.vehicle.serviced", json!({"id": van.to_string(), "params": {"odometer_km": km}}));
        if let Some(key) = key {
            inv = inv.key(key);
        }
        let (k, ctx) = (k.clone(), ctx.clone());
        async move { k.invoke(&ctx, inv).await }
    };
    let van_now = || async { k.get(&admin, "Vehicle", van, false).await.expect("the van") };

    // every_action_says_what_done_means
    for id in ACTIONS {
        let c = k.capability(&admin, id).unwrap_or_else(|e| panic!("{id}: {e:?}"));
        assert_eq!(serde_json::to_value(c.effect).unwrap(), json!("transactional_action"), "{id}");
        assert!(!c.completion.ends_with("is done, committed with this receipt"), "{id} still says the generic completion: {}", c.completion);
        assert!(c.output["properties"].is_object(), "{id} returns no shape: {}", c.output);
    }

    // serviced_repeats_under_one_key
    let first = serviced(&dispatcher, Some("s1"), 15000).await.expect("serviced");
    let again = serviced(&dispatcher, Some("s1"), 15000).await.expect("serviced again");
    assert!(!first.repeated && again.repeated, "the second call with the same key answers what was done");
    assert_eq!(first.result, again.result);
    assert_eq!(van_now().await["last_service_km"].as_i64(), Some(15000));

    // a_change_without_a_key_is_refused
    let before = van_now().await;
    assert!(serviced(&dispatcher, None, 20000).await.is_err(), "no key, no change");
    assert_eq!(van_now().await["last_service_km"], before["last_service_km"]);
    assert_eq!(van_now().await["odometer_km"], before["odometer_km"]);

    // someone_without_the_right_is_refused
    let refused = serviced(&dan, Some("s2"), 30000).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))), "a driver may not service a vehicle: {refused:?}");
    assert_eq!(van_now().await["last_service_km"], before["last_service_km"]);
}
