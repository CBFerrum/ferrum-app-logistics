//! Fuel-card lines loaded once each (logistics-5), against a real PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`;
//! reset first): a line names its vehicle by the card; an unknown card, or another vehicle's, is refused; a line loaded
//! twice, or at the same moment, is kept once; the odometer still never goes back; a loaded line is kept as it came;
//! importing is a right of its own; and a log typed by hand is as before.

mod common;

use common::{W, dec, obj, run, uid};
use ferrum_kernel::Error;
use serde_json::{Value, json};

#[test]
fn fuel_card_lines() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("fuel").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let dan = w.user("dan", "Driver").await;
    let vehicle = |reg: &str, card: Option<&str>| json!({"registration": reg, "capacity_kg": "800", "fuel_card": card});
    let van1 = uid(&w.insert(&dispatcher, "Vehicle", vehicle("VAN-1", Some("CARD-1"))).await["id"]);
    let van2 = uid(&w.insert(&dispatcher, "Vehicle", vehicle("VAN-2", Some("CARD-2"))).await["id"]);
    let van3 = uid(&w.insert(&dispatcher, "Vehicle", vehicle("VAN-3", Some("CARD-3"))).await["id"]);
    let plain = uid(&w.insert(&dispatcher, "Vehicle", vehicle("VAN-4", None)).await["id"]);
    let _spare = w.insert(&dispatcher, "Vehicle", vehicle("VAN-5", None)).await;
    let line = |card: &str, reference: &str, date: &str, km: Option<i64>| json!({"fuel_card": card, "external_ref": reference, "date": date, "litres": "40", "cost": "3200", "odometer_km": km});
    let refused = |r: Result<ferrum_kernel::Doc, Error>, says: &str| {
        let text = format!("{r:?}");
        assert!(matches!(r, Err(Error::Validation(_) | Error::Invalid(_))) && text.contains(says), "expected a refusal saying {says:?}: {text}");
    };

    // a_line_finds_its_vehicle_by_card
    let first = w.insert(&dispatcher, "FuelLog", line("CARD-1", "ST-1", "2026-11-02", Some(12000))).await;
    assert_eq!((first["vehicle"].as_str(), first["source"].as_str()), (Some(van1.to_string().as_str()), Some("Fuel Card")));
    assert_eq!(w.get("Vehicle", van1).await["odometer_km"].as_i64(), Some(12000), "the vehicle's reading moved on");

    // an_unknown_card_is_refused, and a_card_of_another_vehicle_is_refused
    refused(w.k.insert(&dispatcher, "FuelLog", obj(line("NOPE", "ST-9", "2026-11-02", None))).await, "no vehicle holds this card");
    let mut other = line("CARD-2", "ST-8", "2026-11-02", None);
    other["vehicle"] = json!(van1.to_string());
    refused(w.k.insert(&dispatcher, "FuelLog", obj(other)).await, "is not this vehicle's card");
    assert!(w.list("FuelLog", json!({"external_ref": "ST-9"})).await.is_empty() && w.list("FuelLog", json!({"external_ref": "ST-8"})).await.is_empty());

    // a_line_loaded_twice_is_kept_once
    let l2 = line("CARD-2", "ST-2", "2026-11-03", None);
    let (made, failed) = w.k.import_rows(&dispatcher, "FuelLog", &[l2.clone(), l2.clone()]).await.expect("imported");
    assert_eq!((made.len(), failed.len()), (1, 1), "{made:?} {failed:?}");
    assert_eq!(failed[0]["row"].as_i64(), Some(1));
    assert_eq!(w.list("FuelLog", json!({"external_ref": "ST-2"})).await.len(), 1);

    // two_loads_at_once_keep_one: both wait behind the vehicle's row, then race for the reference
    let mut hold = w.k.db.tenant_tx(w.tenant).await.unwrap();
    sqlx::query("select id from e_vehicle where tenant_id = $1 and id = $2 for update").bind(w.tenant).bind(van2).fetch_one(&mut *hold).await.unwrap();
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (k, who) = (w.k.clone(), dispatcher.clone());
            let row = obj(line("CARD-2", "ST-3", "2026-11-04", Some(30000)));
            tokio::spawn(async move { k.insert(&who, "FuelLog", row).await })
        })
        .collect();
    for _ in 0..600 {
        let waiting: i64 =
            sqlx::query_scalar("select count(*) from pg_stat_activity where datname = current_database() and cardinality(pg_blocking_pids(pid)) > 0")
                .fetch_one(&w.pool)
                .await
                .unwrap();
        if waiting >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    hold.commit().await.unwrap();
    let mut won = 0;
    for r in racers {
        won += r.await.unwrap().is_ok() as i32;
    }
    assert_eq!((won, w.list("FuelLog", json!({"external_ref": "ST-3"})).await.len()), (1, 1), "one log for the reference");

    // a_loaded_line_moves_the_odometer_and_obeys_it
    let (made, failed) =
        w.k.import_rows(
            &dispatcher,
            "FuelLog",
            &[
                line("CARD-3", "ST-4", "2026-11-05", Some(10000)),
                line("CARD-3", "ST-5", "2026-11-03", Some(12000)),
                line("CARD-3", "ST-6", "2026-11-06", Some(10500)),
            ],
        )
        .await
        .expect("imported");
    assert_eq!((made.len(), failed.len()), (2, 1), "{failed:?}");
    assert_eq!((failed[0]["row"].as_i64(), failed[0].to_string().contains("never goes back")), (Some(1), true), "{failed:?}");
    assert_eq!(w.get("Vehicle", van3).await["odometer_km"].as_i64(), Some(10500));

    // a_statement_line_is_kept_as_it_came
    let id = uid(&first["id"]);
    let changed = w.k.update(&dispatcher, "FuelLog", id, obj(json!({"litres": "99"})), None).await;
    assert!(matches!(changed, Err(Error::Invalid(_) | Error::Validation(_))) && format!("{changed:?}").contains("kept as it came"), "{changed:?}");
    let noted = w.k.update(&dispatcher, "FuelLog", id, obj(json!({"note": "Checked against the receipt"})), None).await.expect("a note is taken");
    assert_eq!((noted["note"].as_str(), dec(&noted["litres"])), (Some("Checked against the receipt"), 40.0));

    // a_driver_cannot_import
    let r = w.k.import_rows(&dan, "FuelLog", &[line("CARD-1", "ST-7", "2026-11-07", None)]).await;
    assert!(matches!(r, Err(Error::Forbidden(_))), "{r:?}");
    assert!(w.list("FuelLog", json!({"external_ref": "ST-7"})).await.is_empty());

    // a_typed_log_is_as_before
    let typed = w.insert(&dispatcher, "FuelLog", json!({"vehicle": plain.to_string(), "date": "2026-11-08", "litres": "30", "odometer_km": 500})).await;
    assert_eq!((typed["source"].as_str(), typed["external_ref"].clone(), typed["fuel_card"].clone()), (Some("Entered"), Value::Null, Value::Null));
}
