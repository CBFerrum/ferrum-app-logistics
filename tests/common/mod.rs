//! What the batch suites share: a booted kernel with ERP and Logistics registered as the server registers them, one
//! workspace, its administrator, and a few helpers. Each suite resets the schema, so suites run one after another.
#![allow(dead_code)]

use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, Doc, HookRegistry, Kernel, KernelSettings, ListQuery};
use ferrum_meta::Catalog;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

pub fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap()
}

pub fn uid(v: &Value) -> Uuid {
    v.as_str().unwrap_or_else(|| panic!("not an id: {v}")).parse().unwrap()
}

pub fn dec(v: &Value) -> f64 {
    v.as_str().map(|s| s.parse().unwrap()).or_else(|| v.as_f64()).unwrap_or_else(|| panic!("not a number: {v}"))
}

/// Runs a suite's scenario on its own task with room for the stack.
pub fn run<F: std::future::Future<Output = ()> + Send + 'static>(scenario: F) {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_stack_size(16 << 20).build().unwrap();
    rt.block_on(async { tokio::spawn(scenario).await.unwrap() });
}

pub struct W {
    pub k: Arc<Kernel>,
    pub admin: Ctx,
    pub pool: sqlx::PgPool,
    pub tenant: Uuid,
    pub slug: String,
}

impl W {
    pub async fn boot(slug: &str) -> W {
        let url =
            std::env::var("FERRUM_LOGISTICS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_logistics_test".into());
        let db = Db::connect(DbConfig { url, max_connections: 16, ..Default::default() }).await.expect("connect");
        let pool = db.pool.clone();
        sqlx::raw_sql("drop schema if exists public cascade; create schema public;").execute(&pool).await.expect("reset");
        let mut packages = ferrum_domain::packages().expect("platform packages");
        packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
        // Its connector with Maps needs Maps beside it: the suites that boot without Maps leave it out (tests/maps_it.rs has it).
        packages.extend(ferrum_app_logistics::packages().expect("app packages").into_iter().filter(|p| p.name() != "logistics_maps"));
        let catalog = Catalog::from_packages(packages).expect("catalog");
        let mut hooks = HookRegistry::default();
        ferrum_domain::register(&mut hooks);
        hooks.app("erp", &[], ferrum_app_erp::register);
        hooks.app("logistics", &[], ferrum_app_logistics::register);
        hooks.own("logistics", &["logistics".to_string()]);
        for r in ferrum_app_logistics::reports() {
            ferrum_domain::reports::add_source(r);
        }
        let k = Kernel::boot(db, catalog, hooks, KernelSettings::default(), None).await.expect("boot");
        ferrum_domain::maintenance(&k).await.expect("partitions");
        let tenant = k
            .create_tenant(NewTenant {
                slug: slug.into(),
                name: format!("{slug} Freight"),
                admin_email: format!("admin@{slug}.test"),
                admin_password: "Correct-Horse-9".into(),
                admin_name: None,
                packages: vec!["logistics".into()],
                settings: Some(json!({"fiscal_year_start_month": 4, "timezone": "Asia/Kolkata"})),
            })
            .await
            .expect("tenant");
        let session = k.login(slug, &format!("admin@{slug}.test"), "Correct-Horse-9").await.expect("login");
        let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
        W { k, admin, pool, tenant, slug: slug.into() }
    }

    /// A person with one role, signed in.
    pub async fn user(&self, name: &str, role: &str) -> Ctx {
        let email = format!("{name}@{}.test", self.slug);
        let id = self.k.create_user(&self.admin, &email, &email, Some("Correct-Horse-9"), &[role.to_string()], false).await.expect("user");
        let s = self.k.login(&self.slug, &email, "Correct-Horse-9").await.expect("login");
        self.k.load_ctx(self.tenant, id, Some(s.token_version), "it".into()).await.expect("ctx")
    }

    pub async fn insert(&self, ctx: &Ctx, entity: &str, v: Value) -> Doc {
        self.k.insert(ctx, entity, obj(v)).await.unwrap_or_else(|e| panic!("insert {entity}: {e:?}"))
    }

    pub async fn get(&self, entity: &str, id: Uuid) -> Doc {
        self.k.get(&self.admin, entity, id, false).await.unwrap_or_else(|e| panic!("get {entity}: {e:?}"))
    }

    pub async fn list(&self, entity: &str, filters: Value) -> Vec<Doc> {
        let q = ListQuery { filters: ferrum_kernel::query::parse_filters(&filters).unwrap(), limit: Some(200), ..Default::default() };
        self.k.list(&self.admin, entity, &q).await.unwrap().rows
    }

    pub async fn find(&self, entity: &str, filters: Value) -> Doc {
        let rows = self.list(entity, filters.clone()).await;
        assert_eq!(rows.len(), 1, "{entity} {filters}");
        rows[0].clone()
    }

    /// A company with its standard chart, and the account called `name` in it.
    pub async fn company(&self, name: &str, abbr: &str) -> Uuid {
        let inr = self.find("Currency", json!({"code": "INR"})).await;
        uid(&self.insert(&self.admin, "Company", json!({"company_name": name, "abbr": abbr, "default_currency": inr["id"]})).await["id"])
    }

    pub async fn account(&self, company: Uuid, name: &str) -> Uuid {
        uid(&self.find("Account", json!({"account_name": name, "company": company.to_string()})).await["id"])
    }
}

/// A depot, a van with a rate and a licensed driver: what a trip needs.
pub struct Fleet {
    pub hub: Uuid,
    pub van: Uuid,
    pub driver: Uuid,
}

impl W {
    pub async fn fleet(&self, dispatcher: &Ctx, driver_name: &str) -> Fleet {
        let hub = uid(&self.insert(dispatcher, "Depot", json!({"depot_name": "North Hub", "latitude": "12.9700", "longitude": "77.5900"})).await["id"]);
        let van = uid(&self
            .insert(dispatcher, "Vehicle", json!({"registration": "VAN-1", "capacity_kg": "800", "depot": hub.to_string(), "cost_per_km": "10.00"}))
            .await["id"]);
        let email = format!("{driver_name}@{}.test", self.slug);
        let driver = json!({"full_name": driver_name, "email": email, "licence_number": "DL-1", "licence_expires_on": "2030-12-31", "status": "Active"});
        let driver = uid(&self.insert(dispatcher, "Driver", driver).await["id"]);
        Fleet { hub, van, driver }
    }

    /// A planned trip with one stop a few kilometres out; `extra` overrides or adds fields.
    pub async fn trip(&self, who: &Ctx, f: &Fleet, extra: Value) -> Uuid {
        let mut v = json!({"date": "2026-11-10", "depot": f.hub.to_string(), "vehicle": f.van.to_string(), "driver": f.driver.to_string(),
                           "stops": [{"address": "Ana's Cafe, 1 Airport Road", "latitude": "13.0500", "longitude": "77.7000", "weight_kg": "5"}]});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        uid(&self.insert(who, "Trip", v).await["id"])
    }

    pub async fn act(&self, who: &Ctx, trip: Uuid, action: &str) -> Result<Value, ferrum_kernel::Error> {
        self.k.run_action(who, "Trip", trip, action, Value::Null).await
    }

    /// Dispatches the trip and proves each of its stops not home (no one took the goods), so it can be completed.
    pub async fn out_and_proved(&self, who: &Ctx, trip: Uuid) {
        self.act(who, trip, "dispatch").await.expect("dispatched");
        let stops = self.get("Trip", trip).await["stops"].as_array().unwrap().len() as i64;
        for n in 1..=stops {
            self.k.run_action(who, "Trip", trip, "record_proof", json!({"stop": n, "outcome": "Not Home"})).await.expect("proved");
        }
    }

    /// What the other backends of this database are doing, for a failure to say.
    pub async fn activity(&self) -> String {
        let rows: Vec<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
            "select state, wait_event_type, wait_event, left(query, 110) from pg_stat_activity where datname = current_database() and pid <> pg_backend_pid() and state <> 'idle'",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default();
        format!("{rows:?}")
    }

    /// Waits until `n` backends are waiting on a lock in this database (those queued behind the first waiter are blocked by it, not by the holder).
    pub async fn blocked_behind(&self, _holder: i32, n: i64) {
        for _ in 0..600 {
            let blocked: i64 =
                sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and cardinality(pg_blocking_pids(pid)) > 0")
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
            if blocked >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{n} callers never queued behind the held row: {}", self.activity().await);
    }
}
