//! A trip given to an outside carrier (logistics-6), against a real PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`;
//! reset first): it names a supplier, no vehicle or driver of ours; dispatch writes the carrier on its delivery notes
//! and refuses a disabled one; only a dispatcher records its stops; its cost is the agreed freight, posted once as
//! owed to the carrier; and trips of our own fleet are held to what they were.

mod common;

use common::{W, dec, run, uid};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Error};
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn a_carriers_trip() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("carrier").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let dan = w.user("dan", "Driver").await;
    let company = w.company("Carrier Freight", "CF").await;
    let other = w.company("Other Freight", "OF").await;
    let acct = |c: Uuid, n: &'static str| {
        let w = &w;
        async move { w.account(c, n).await.to_string() }
    };
    let (freight, applied, owed) =
        (acct(company, "Freight and Forwarding").await, acct(company, "Manufacturing Overheads Absorbed").await, acct(company, "Accrued Expenses").await);
    let (freight2, applied2) = (acct(other, "Freight and Forwarding").await, acct(other, "Manufacturing Overheads Absorbed").await);
    let f = w.fleet(&dispatcher, "dan").await;
    let swift = uid(&w.insert(&w.admin, "Supplier", json!({"supplier_name": "Swift Carrier"})).await["id"]);
    let gone = uid(&w.insert(&w.admin, "Supplier", json!({"supplier_name": "Gone Carrier"})).await["id"]);
    let carrier_trip = |date: &str, extra: Value| {
        let mut v = json!({"date": date, "depot": f.hub.to_string(), "carried_by": "Carrier", "carrier": swift.to_string(), "carrier_reference": "KA-99-1234", "agreed_freight": "2500",
                           "company": company.to_string(), "stops": [{"address": "Ana's Cafe, 1 Airport Road", "latitude": "13.0500", "longitude": "77.7000", "weight_kg": "5"}]});
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap());
        v
    };
    let entries = |c: Uuid| w.list("JournalEntry", json!({"company": c.to_string()}));

    // a_carriers_trip_needs_no_vehicle_or_driver
    let trip = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-10", json!({}))).await["id"]);
    let both = w.k.insert(&dispatcher, "Trip", common::obj(carrier_trip("2026-11-11", json!({"vehicle": f.van.to_string()})))).await;
    assert!(format!("{both:?}").contains("a carrier's trip names no vehicle or driver of ours"), "{both:?}");
    let own =
        w.k.insert(
            &dispatcher,
            "Trip",
            common::obj(json!({"date": "2026-11-11", "depot": f.hub.to_string(), "stops": [{"address": "Nowhere", "weight_kg": "1"}]})),
        )
        .await;
    assert!(format!("{own:?}").to_lowercase().contains("vehicle"), "an own-fleet trip still needs a vehicle: {own:?}");

    // dispatch_writes_the_carrier_on_the_notes (a delivery note on the trip's stop)
    let services = w.find("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = w.find("Uom", json!({"uom_name": "Nos"})).await;
    let parcel = uid(&w
        .insert(
            &w.admin,
            "Item",
            json!({"item_code": "HAMPER", "item_name": "Hamper", "item_group": services["id"], "stock_uom": nos["id"], "is_stock_item": false}),
        )
        .await["id"]);
    let stores = w.find("Warehouse", json!({"warehouse_name": "Stores", "company": company.to_string()})).await;
    let customer = uid(&w.insert(&w.admin, "Customer", json!({"customer_name": "Ana's Cafe", "customer_type": "Company"})).await["id"]);
    let note = uid(&w
        .insert(&w.admin, "DeliveryNote", json!({"company": company.to_string(), "customer": customer.to_string(), "set_warehouse": stores["id"], "items": [{"item": parcel.to_string(), "qty": "1", "rate": "500"}]}))
        .await["id"]);
    w.k.submit(&w.admin, "DeliveryNote", note, None).await.expect("submitted");
    let with_note = uid(&w
        .insert(
            &dispatcher,
            "Trip",
            carrier_trip("2026-11-12", json!({"stops": [{"delivery_note": note.to_string(), "address": "Ana's Cafe, 1 Airport Road", "latitude": "13.0500", "longitude": "77.7000", "weight_kg": "5"}]})),
        )
        .await["id"]);
    w.act(&dispatcher, with_note, "dispatch").await.expect("dispatched with no vehicle of ours");
    let n = w.get("DeliveryNote", note).await;
    assert_eq!((n["transporter"].as_str(), n["vehicle_no"].as_str()), (Some("Swift Carrier"), Some("KA-99-1234")), "the carrier is on the note");

    // a_disabled_carrier_is_not_dispatched
    let shaky = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-13", json!({"carrier": gone.to_string()}))).await["id"]);
    w.k.update(&w.admin, "Supplier", gone, common::obj(json!({"disabled": true})), None).await.expect("disabled");
    let r = w.act(&dispatcher, shaky, "dispatch").await;
    assert!(matches!(r, Err(Error::Invalid(_) | Error::Validation(_))) && format!("{r:?}").contains("is disabled"), "{r:?}");

    // a_dispatcher_records_the_carriers_stops, and a_driver_cannot_record_for_a_carrier
    let proof = |who: &Ctx, trip: Uuid| {
        let (k, who) = (w.k.clone(), who.clone());
        async move { k.run_action(&who, "Trip", trip, "record_proof", json!({"stop": 1, "outcome": "Not Home"})).await }
    };
    let r = proof(&dan, with_note).await;
    assert!(matches!(&r, Err(Error::Forbidden(m)) if m.contains("a dispatcher records what the carrier reports")), "{r:?}");
    proof(&dispatcher, with_note).await.expect("a dispatcher records what the carrier reports");

    // its_cost_is_the_agreed_freight (no settings yet: nothing is posted)
    let done = w.act(&dispatcher, with_note, "complete").await.expect("completed");
    assert_eq!(dec(&done["cost"]), 2500.0);
    w.act(&dispatcher, trip, "dispatch").await.expect("dispatched");
    proof(&dispatcher, trip).await.expect("proved");
    let free = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-14", json!({"agreed_freight": null}))).await["id"]);
    w.act(&dispatcher, free, "dispatch").await.expect("dispatched");
    proof(&dispatcher, free).await.expect("proved");
    let done = w.act(&dispatcher, free, "complete").await.expect("completed");
    assert!(done["cost"].is_null(), "none agreed: no cost {done}");
    assert_eq!(entries(company).await.len(), 0);

    // a_carriers_trip_posts_what_is_owed_once, and without_an_owed_account_it_is_not_posted
    w.insert(
        &w.admin,
        "LogisticsSettings",
        json!({"post_trip_costs": true, "cost_accounts": [
            {"company": company.to_string(), "freight_account": freight, "applied_account": applied, "owed_account": owed},
            {"company": other.to_string(), "freight_account": freight2, "applied_account": applied2}]}),
    )
    .await;
    let complete = |trip: Uuid, key: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let inv = Invocation::new("logistics.trip.complete", json!({"id": trip.to_string()})).key(key);
        async move { k.invoke(&who, inv).await }
    };
    let first = complete(trip, "c1").await.expect("completed and posted");
    assert!(first.result["cost_entry"].is_string(), "the carrier\'s charge is posted: {}", first.result);
    let again = complete(trip, "c1").await.expect("repeated");
    assert!(!first.repeated && again.repeated);
    let rows = entries(company).await;
    assert_eq!(rows.len(), 1, "one entry owed to the carrier");
    // A list's rows come without their lines: the entry is read whole.
    let entry = w.get("JournalEntry", uid(&rows[0]["id"])).await;
    let lines = entry["accounts"].as_array().unwrap();
    let line = |account: &str| lines.iter().find(|l| l["account"].as_str() == Some(account)).cloned().unwrap_or_else(|| panic!("no line on {account}"));
    assert_eq!((dec(&line(&freight)["debit"]), dec(&line(&owed)["credit"])), (2500.0, 2500.0), "freight debited, the owed account credited");
    let elsewhere = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-15", json!({"company": other.to_string()}))).await["id"]);
    w.act(&dispatcher, elsewhere, "dispatch").await.expect("dispatched");
    proof(&dispatcher, elsewhere).await.expect("proved");
    let done = w.act(&dispatcher, elsewhere, "complete").await.expect("completed all the same");
    assert!(done["cost_entry"].is_null() && done["cost_not_posted"].as_str().is_some_and(|s| s.contains("no freight owed account")), "{done}");
    assert_eq!(entries(other).await.len(), 0);

    // two_carrier_trips_on_one_day_both_dispatch: no vehicle or driver of ours is out twice
    let a = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-20", json!({}))).await["id"]);
    let b = uid(&w.insert(&dispatcher, "Trip", carrier_trip("2026-11-20", json!({}))).await["id"]);
    w.act(&dispatcher, a, "dispatch").await.expect("the first goes out");
    w.act(&dispatcher, b, "dispatch").await.expect("and the second, the same day");
}
