//! Logistics and fleets (FERRUM-INDUSTRY-009): depots, vehicles and drivers, trips dispatched
//! with their stops in order, deliveries and collections in their windows, proof of delivery, and
//! the fleet's fuel, services and costs.
//!
//! * `geo`: distances as the crow flies, and stops ordered nearest first from the depot. Road
//!   routing, geocoding and live tracking need a maps provider (BLOCK-MAPS-KEY).
//! * `trips`: stops ordered by their windows, nearest first among those opening together; a trip
//!   is dispatched only with a vehicle on the road that carries its load, a driver licensed on the
//!   day, neither out on another trip at the time, its delivery notes submitted and its return
//!   notes in draft, each on no other open trip; completed, its cost is its distance at the
//!   vehicle's rate.
//! * `pod`: the trip's driver records each stop delivered, collected or failed, with who took or
//!   handed over the goods and their signature or a photo; a collection's return note is then
//!   submitted, and a stop proved after its window closed is late.
//! * `fleet`: fuel logs moving the odometer on, services due by the day or the kilometres, and
//!   Fleet Costs.
//! * `site`: a driver's dispatched trips of the day, found by the address they signed in with.
//!
//! This app's own design; no code was copied (docs/PROVENANCE.md). Hooks are registered per entity,
//! so a workspace without the `logistics` package never runs them.

mod books;
mod fleet;
mod geo;
mod keys;
mod maps;
mod notify;
mod pod;
mod site;
mod trips;

use chrono::NaiveDate;
use ferrum_domain::reports::ReportSource;
use ferrum_domain::util::s;
use ferrum_kernel::{Ctx, Doc, HookRegistry, Kernel, Result};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

/// Registers this app's document hooks, and drivers' endpoint.
/// Call it inside the platform's registration of the app, `hooks.app("logistics", …)`: it takes its own vault handle
/// there, which proves its calls of ERP's operations are its own (`keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    let site: Arc<dyn ferrum_kernel::Site> = Arc::new(site::LogisticsSite);
    keys::remember(&site, hooks.vault());
    hooks
        .register("Trip", Arc::new(trips::TripHook))
        .register("ProofOfDelivery", Arc::new(pod::ProofHook))
        .register("Vehicle", Arc::new(fleet::VehicleHook))
        .register("FuelLog", Arc::new(fleet::FuelHook))
        .register("VehicleService", Arc::new(fleet::ServiceHook))
        .register("LogisticsSettings", Arc::new(books::SettingsHook))
        .add_site("logistics", site);
    // The connector with Maps: only where Logistics on the Map is installed.
    hooks.scoped(&[maps::PACKAGE.to_string()], |h| {
        h.register("Trip", Arc::new(maps::TripHook))
            .register("Depot", Arc::new(maps::DepotHook))
            .register("DayPlan", Arc::new(maps::PlanHook))
            .add_event_sink(Arc::new(maps::Events));
    });
}

/// The manifest of the connector app with Maps (`connectors/maps/app.yaml`): its package is `logistics_maps`, its code this
/// crate's. It ships with Logistics.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/maps/app.yaml");

/// This app's reports: Fleet Costs.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(fleet::FleetReports)]
}

/// Upkeep, for one workspace: services falling due on its own day are marked due.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    upkeep(k, tenant, None).await
}

/// Upkeep as on `today`, for tests.
pub async fn maintenance_on(k: &Kernel, tenant: Uuid, today: NaiveDate) -> Result<()> {
    upkeep(k, tenant, Some(today)).await
}

async fn upkeep(k: &Kernel, tenant: Uuid, day: Option<NaiveDate>) -> Result<()> {
    let s = k.registry.schema(tenant).await?;
    let today = day.unwrap_or_else(|| Ctx::system(tenant, s.clone()).today());
    fleet::upkeep(k, tenant, s, today).await
}

/// A document from JSON.
pub(crate) fn obj(v: Value) -> Doc {
    v.as_object().cloned().unwrap_or_default()
}

/// A status, for messages.
pub(crate) fn status<'a>(doc: &'a Doc, default: &'a str) -> &'a str {
    s(doc, "status").unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("logistics".to_string(), vec![])]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("logistics", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
    }

    #[test]
    fn the_connector_with_maps_is_a_package_of_its_own() {
        let catalog = ferrum_meta::catalog::load_embedded(EMBEDDED).expect("packages");
        let connector = catalog.iter().find(|p| p.name() == maps::PACKAGE).expect("the connector's package");
        assert_eq!(connector.manifest.depends, ["logistics", "maps"]);
        let uses: Vec<&str> = connector.manifest.uses.iter().map(|u| u.capability.as_str()).collect();
        assert!(uses.contains(&"maps.route_plan.create") && uses.contains(&"maps.location_share.create"), "{uses:?}");
        assert!(CONNECTOR_MANIFEST.contains("packages: [logistics_maps]"));
    }
}
