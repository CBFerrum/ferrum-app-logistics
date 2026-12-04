//! Loads by volume and pallets, stop times and contacts (S6 L1), against a real PostgreSQL
//! (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; reset first): a stop's volume and pallets come from its goods like its weight;
//! unknown is not nothing, but only matters to a vehicle that states a volume; dispatch refuses a load over a stated
//! capacity; pallets round up a line at a time; and a contact's details are erased on request.

mod common;

use common::{W, dec, run, uid};
use ferrum_kernel::{Ctx, Error};
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn loads_by_volume_and_pallets() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("load").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let company = w.company("Load Freight", "LF").await;
    let f = w.fleet(&dispatcher, "dan").await;
    let services = w.find("ItemGroup", json!({"group_name": "Services"})).await;
    let nos = w.find("Uom", json!({"uom_name": "Nos"})).await;
    let stores = w.find("Warehouse", json!({"warehouse_name": "Stores", "company": company.to_string()})).await;
    let customer = uid(&w.insert(&w.admin, "Customer", json!({"customer_name": "Ana's Cafe", "customer_type": "Company"})).await["id"]);
    let item = |code: &'static str, extra: Value| {
        let w = &w;
        let (services, nos) = (services.clone(), nos.clone());
        async move {
            let mut v = json!({"item_code": code, "item_name": code, "item_group": services["id"], "stock_uom": nos["id"], "is_stock_item": false});
            v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
            uid(&w.insert(&w.admin, "Item", v).await["id"])
        }
    };
    let boxes = item("BOX", json!({"logistics_volume_m3": "0.5", "logistics_per_pallet": 10})).await;
    let pipes = item("PIPE", json!({"logistics_volume_m3": "0.1", "logistics_per_pallet": 4})).await;
    let bare = item("BARE", json!({})).await;
    let note = |lines: Value| {
        let (w, stores) = (&w, stores.clone());
        async move {
            let dn = uid(&w
                .insert(
                    &w.admin,
                    "DeliveryNote",
                    json!({"company": company.to_string(), "customer": customer.to_string(), "set_warehouse": stores["id"], "items": lines}),
                )
                .await["id"]);
            w.k.submit(&w.admin, "DeliveryNote", dn, None).await.expect("submitted");
            dn
        }
    };
    let line = |item: Uuid, qty: &str| json!({"item": item.to_string(), "qty": qty, "rate": "10"});
    let vehicle = |reg: &str, extra: Value| {
        let (w, dispatcher, hub) = (&w, &dispatcher, f.hub);
        let reg = reg.to_string();
        async move {
            let mut v = json!({"registration": reg, "capacity_kg": "1000", "depot": hub.to_string()});
            v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
            uid(&w.insert(dispatcher, "Vehicle", v).await["id"])
        }
    };
    let van = vehicle("VAN-9", json!({"capacity_m3": "3", "capacity_pallets": 2})).await;
    let plain = vehicle("VAN-8", json!({})).await;
    let trip_of = |dn: Option<Uuid>, vehicle: Uuid, date: &str, stop: Value| {
        let (w, dispatcher, hub, driver) = (&w, &dispatcher, f.hub, f.driver);
        let mut s = json!({"address": "Ana's Cafe, 1 Airport Road", "weight_kg": "5", "delivery_note": dn.map(|d| d.to_string())});
        s.as_object_mut().unwrap().extend(stop.as_object().cloned().unwrap_or_default());
        let date = date.to_string();
        async move {
            let v = w
                .insert(
                    dispatcher,
                    "Trip",
                    json!({"date": date, "depot": hub.to_string(), "vehicle": vehicle.to_string(), "driver": driver.to_string(), "stops": [s]}),
                )
                .await;
            (uid(&v["id"]), v)
        }
    };
    let dispatch = |trip: Uuid| {
        let (k, who): (_, Ctx) = (w.k.clone(), dispatcher.clone());
        async move { k.run_action(&who, "Trip", trip, "dispatch", Value::Null).await }
    };

    // volume_comes_from_items_like_weight
    let (_, trip) = trip_of(Some(note(json!([line(boxes, "4")])).await), van, "2026-11-10", json!({})).await;
    assert_eq!(
        (dec(&trip["stops"][0]["volume_m3"]), dec(&trip["total_volume_m3"]), trip["total_pallets"].as_i64()),
        (2.0, 2.0, Some(1)),
        "four boxes at half a cubic metre, on one pallet"
    );

    // pallets_round_up_per_line: 25 boxes on 3 pallets and 5 pipes on 2, never on a pallet together
    let (_, trip) = trip_of(Some(note(json!([line(boxes, "25"), line(pipes, "5")])).await), plain, "2026-11-10", json!({})).await;
    assert_eq!((trip["total_pallets"].as_i64(), dec(&trip["total_volume_m3"])), (Some(5), 13.0));

    // unknown_volume_refuses_dispatch_only_when_the_vehicle_has_a_volume_capacity
    let (to_van, v) = trip_of(Some(note(json!([line(bare, "1")])).await), van, "2026-11-11", json!({})).await;
    assert_eq!(v["stops"][0]["volume_unknown"], json!(true), "no volume on the item: unknown, not nothing");
    let r = dispatch(to_van).await;
    assert!(matches!(&r, Err(Error::Validation(_) | Error::Invalid(_))) && format!("{r:?}").contains("volume of BARE is not known"), "{r:?}");
    let (to_plain, _) = trip_of(Some(note(json!([line(bare, "1")])).await), plain, "2026-11-12", json!({})).await;
    dispatch(to_plain).await.expect("a vehicle that states no volume takes it");

    // dispatch_refuses_over_volume
    let (big, _) = trip_of(Some(note(json!([line(boxes, "8")])).await), van, "2026-11-13", json!({})).await;
    let r = dispatch(big).await;
    assert!(format!("{r:?}").contains("holds 3 m3, and the load is 4 m3"), "{r:?}");

    // dispatch_refuses_over_pallets (volume and weight fit)
    let (tall, _) = trip_of(None, van, "2026-11-14", json!({"volume_m3": "1", "pallets": 3})).await;
    let r = dispatch(tall).await;
    assert!(format!("{r:?}").contains("takes 2 pallets, and the load is 3 pallets"), "{r:?}");
    let (ok, _) = trip_of(None, van, "2026-11-14", json!({"volume_m3": "1", "pallets": 2})).await;
    dispatch(ok).await.expect("two pallets fit");

    // contact_details_are_erased_on_request
    let (with_contact, _) = trip_of(None, plain, "2026-11-15", json!({"contact_email": "mia@client.test", "contact_phone": "+91 98765 43210"})).await;
    assert_eq!(w.get("Trip", with_contact).await["stops"][0]["contact_email"], "mia@client.test");
    w.k.erase_personal_data(&w.admin, "mia@client.test", "asked to be forgotten").await.expect("erased");
    let stop = w.get("Trip", with_contact).await["stops"][0].clone();
    assert!(stop["contact_email"].as_str().is_none_or(str::is_empty) && stop["contact_phone"].as_str().is_none_or(str::is_empty), "{stop}");
    assert_eq!(stop["address"], "Ana's Cafe, 1 Airport Road", "the rest of the stop stays");

    // erasing_a_stops_contact_empties_its_coordinates: where the customer is goes with the contact
    let (nia, _) = trip_of(None, plain, "2026-11-16", json!({"contact_email": "nia@client.test", "latitude": "13.05", "longitude": "77.7"})).await;
    let (oli, _) = trip_of(None, plain, "2026-11-17", json!({"contact_email": "oli@client.test", "latitude": "12.9", "longitude": "77.6"})).await;
    w.k.erase_personal_data(&w.admin, "nia@client.test", "asked to be forgotten").await.expect("erased");
    let (first, second) = (w.get("Trip", nia).await["stops"][0].clone(), w.get("Trip", oli).await["stops"][0].clone());
    assert!(first["latitude"].is_null() && first["longitude"].is_null(), "the erased contact's place is gone: {first}");
    assert_eq!(first["address"], "Ana's Cafe, 1 Airport Road", "the rest of the stop stays");
    assert_eq!((dec(&second["latitude"]), dec(&second["longitude"])), (12.9, 77.6), "another contact's stop keeps its place");
}
