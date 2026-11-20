//! A vehicle's service history (logistics-3), against a real PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`;
//! reset first): "It Was Serviced" writes the history with the vehicle's readings in one commit; a refused service
//! leaves no history; a service is never made by hand; a repeat under one key is one; a driver reads and does not
//! write; and Fleet Costs shows what the services cost.

mod common;

use common::{W, dec, obj, run, uid};
use ferrum_kernel::Error;
use ferrum_kernel::capability::Invocation;
use serde_json::{Value, json};
use std::collections::HashMap;

#[test]
fn a_vehicles_history() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("service").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let dan = w.user("dan", "Driver").await;
    let garage = uid(&w.insert(&w.admin, "Supplier", json!({"supplier_name": "Quick Garage"})).await["id"]);
    let van = uid(&w.insert(&dispatcher, "Vehicle", json!({"registration": "VAN-1", "capacity_kg": "800"})).await["id"]);
    let serviced = |vehicle: uuid::Uuid, params: Value, key: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let inv = Invocation::new("logistics.vehicle.serviced", json!({"id": vehicle.to_string(), "params": params})).key(key);
        async move { k.invoke(&who, inv).await }
    };
    let history = |vehicle: uuid::Uuid| w.list("VehicleService", json!({"vehicle": vehicle.to_string()}));

    // serviced_writes_the_history
    let done = serviced(
        van,
        json!({"odometer_km": 15000, "next_service_on": "2099-01-01", "work_done": "Oil and filters", "cost": "120.50", "supplier": garage.to_string()}),
        "s1",
    )
    .await
    .expect("serviced");
    let rows = history(van).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(done.result["service"], row["id"], "the answer names the history row");
    assert_eq!((row["kind"].as_str(), row["odometer_km"].as_i64(), row["work_done"].as_str()), (Some("Service"), Some(15000), Some("Oil and filters")));
    assert_eq!(
        (dec(&row["cost"]), row["supplier"].as_str(), row["recorded_by"].as_str()),
        (120.5, Some(garage.to_string().as_str()), Some("desk@service.test"))
    );
    let v = w.get("Vehicle", van).await;
    assert_eq!((v["odometer_km"].as_i64(), v["last_service_km"].as_i64(), v["next_service_on"].as_str()), (Some(15000), Some(15000), Some("2099-01-01")));

    // a_refused_service_leaves_no_history
    let refused = serviced(van, json!({"odometer_km": 100, "work_done": "Never happened"}), "s2").await;
    assert!(format!("{refused:?}").contains("the odometer reads 15000 km already"), "{refused:?}");
    let refused = serviced(van, json!({"odometer_km": 16000, "cost": "-3"}), "s3").await;
    assert!(refused.is_err(), "a cost below nothing is refused");
    assert_eq!(history(van).await.len(), 1, "no history row for a refused service");
    assert_eq!(w.get("Vehicle", van).await["odometer_km"].as_i64(), Some(15000), "and the vehicle is as it was");

    // a_service_is_not_made_by_hand
    let by_hand = w.k.insert(&dispatcher, "VehicleService", obj(json!({"vehicle": van.to_string(), "kind": "Service", "odometer_km": 99999}))).await;
    assert!(
        matches!(&by_hand, Err(Error::Validation(_) | Error::Invalid(_))) && format!("{by_hand:?}").contains("a service is recorded with It Was Serviced"),
        "{by_hand:?}"
    );
    let repair = w
        .insert(
            &dispatcher,
            "VehicleService",
            json!({"vehicle": van.to_string(), "kind": "Repair", "work_done": "New wiper", "cost": "40", "date": "2026-11-01"}),
        )
        .await;
    assert_eq!(repair["recorded_by"], "desk@service.test");
    let v = w.get("Vehicle", van).await;
    assert_eq!((v["odometer_km"].as_i64(), v["last_service_km"].as_i64()), (Some(15000), Some(15000)), "a repair moves no reading");
    let moved = w.k.update(&dispatcher, "VehicleService", uid(&repair["id"]), obj(json!({"kind": "Service"})), None).await;
    assert!(moved.is_err(), "a repair does not become a service");

    // serviced_twice_under_one_key_is_one
    let other = uid(&w.insert(&dispatcher, "Vehicle", json!({"registration": "VAN-2", "capacity_kg": "800"})).await["id"]);
    let first = serviced(other, json!({"odometer_km": 5000}), "v1").await.expect("serviced");
    let again = serviced(other, json!({"odometer_km": 5000}), "v1").await.expect("repeated");
    assert!(!first.repeated && again.repeated);
    assert_eq!(history(other).await.len(), 1, "one row");

    // a_driver_reads_and_does_not_write_history
    let seen = w.k.list(&dan, "VehicleService", &Default::default()).await.expect("a driver lists the history");
    assert!(!seen.rows.is_empty());
    let written = w.k.insert(&dan, "VehicleService", obj(json!({"vehicle": van.to_string(), "kind": "Repair"}))).await;
    assert!(matches!(written, Err(Error::Forbidden(_))), "{written:?}");

    // fleet_costs_shows_service_cost: 120.50 (service, today) and 40 (repair, 1 Nov) in range, none outside it
    let costs = |from: &str, to: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let p: HashMap<String, String> =
            [("from_date", from), ("to_date", to), ("vehicle", &van.to_string())].into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        async move { ferrum_domain::reports::run(&k, &who, "logistics_fleet_costs", &p).await.expect("fleet costs") }
    };
    let today = dispatcher.today().to_string();
    let all = costs("2026-11-01", &today).await;
    assert!(all["columns"].as_array().unwrap().iter().any(|c| c["name"] == "service_cost"), "a Service Cost column");
    assert_eq!(dec(&all["rows"][0]["service_cost"]), 160.5);
    let early = costs("2026-11-01", "2026-11-01").await;
    assert_eq!(dec(&early["rows"][0]["service_cost"]), 40.0, "only the repair of that day");
    let none = costs("2020-01-01", "2020-12-31").await;
    assert_eq!(dec(&none["rows"][0]["service_cost"]), 0.0);
}
