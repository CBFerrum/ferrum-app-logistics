//! Customer messages (S2 L1), against a real PostgreSQL (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; reset first): a
//! stop's customer is told once that the trip is out and once that the stop was delivered, through the platform's
//! sends; a stop's contact is told in place of the customer; a customer with no address is not told; and a stop that
//! was not delivered tells no one it was.

mod common;

use common::{W, run, uid};
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn the_customer_is_told() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("notify").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let f = w.fleet(&dispatcher, "dan").await;
    let ana = uid(&w.insert(&w.admin, "Customer", json!({"customer_name": "Ana's Cafe", "customer_type": "Company", "email": "ana@client.test"})).await["id"]);
    let nobody = uid(&w.insert(&w.admin, "Customer", json!({"customer_name": "No Address Ltd", "customer_type": "Company"})).await["id"]);
    let sent = |template: &str, trip: Uuid, to: &str| {
        let (k, tenant) = (w.k.clone(), w.tenant);
        let (template, to) = (template.to_string(), to.to_string());
        async move {
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let n = sqlx::query_scalar::<_, i64>(
                "select count(*) from message_send where tenant_id = $1 and template = $2 and record_id = $3 and lower(recipient) = $4",
            )
            .bind(tenant)
            .bind(template)
            .bind(trip)
            .bind(to)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            tx.rollback().await.unwrap();
            n
        }
    };
    let trip = |date: &str, customer: Uuid, extra: Value| {
        let (w, dispatcher) = (&w, &dispatcher);
        let mut stop = json!({"address": "1 Airport Road", "customer": customer.to_string(), "weight_kg": "5", "window_from": "09:00", "window_to": "11:00"});
        stop.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
        let date = date.to_string();
        let (hub, van, driver) = (f.hub, f.van, f.driver);
        async move {
            uid(&w
                .insert(
                    dispatcher,
                    "Trip",
                    json!({"date": date, "depot": hub.to_string(), "vehicle": van.to_string(), "driver": driver.to_string(), "stops": [stop]}),
                )
                .await["id"])
        }
    };
    let proof = |trip: Uuid, outcome: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let params = json!({"stop": 1, "outcome": outcome, "received_by": "Ana", "photo": "/files/door.jpg"});
        async move { k.run_action(&who, "Trip", trip, "record_proof", params).await.expect("proved") }
    };

    // out_for_delivery_tells_the_customer_once
    let first = trip("2026-11-10", ana, json!({})).await;
    assert_eq!(sent(common_out(), first, "ana@client.test").await, 0, "nothing before it goes out");
    w.act(&dispatcher, first, "dispatch").await.expect("out");
    let told = sent(common_out(), first, "ana@client.test").await;
    assert!(told >= 1, "the customer is told it is out");
    assert!(w.get("Trip", first).await["stops"][0]["told_out_at"].is_string(), "and the stop keeps when");
    assert_eq!(sent("logistics.delivered", first, "ana@client.test").await, 0);

    // delivered: told once, and the first message is not sent again
    proof(first, "Delivered").await;
    let delivered = sent("logistics.delivered", first, "ana@client.test").await;
    assert!(delivered >= 1 && w.get("Trip", first).await["stops"][0]["told_delivered_at"].is_string());
    assert_eq!(sent(common_out(), first, "ana@client.test").await, told, "not told again that it is out");
    w.act(&dispatcher, first, "complete").await.expect("completed");
    assert_eq!(
        (sent(common_out(), first, "ana@client.test").await, sent("logistics.delivered", first, "ana@client.test").await),
        (told, delivered),
        "completing tells no one"
    );

    // a stop that was not delivered tells no one it was
    let second = trip("2026-11-11", ana, json!({})).await;
    w.act(&dispatcher, second, "dispatch").await.expect("out");
    proof(second, "Not Home").await;
    assert_eq!(sent("logistics.delivered", second, "ana@client.test").await, 0);

    // the stop's contact is told in place of the customer
    let third = trip("2026-11-12", ana, json!({"contact_email": "mia@client.test"})).await;
    w.act(&dispatcher, third, "dispatch").await.expect("out");
    assert_eq!((sent(common_out(), third, "mia@client.test").await >= 1, sent(common_out(), third, "ana@client.test").await), (true, 0));

    // a customer with no address is not told, and the trip goes all the same
    let fourth = trip("2026-11-13", nobody, json!({})).await;
    w.act(&dispatcher, fourth, "dispatch").await.expect("out");
    let mut tx = w.k.db.tenant_tx(w.tenant).await.unwrap();
    let rows: i64 = sqlx::query_scalar("select count(*) from message_send where tenant_id = $1 and record_id = $2")
        .bind(w.tenant)
        .bind(fourth)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(rows, 0);
    assert!(w.get("Trip", fourth).await["stops"][0]["told_out_at"].is_null());
}

fn common_out() -> &'static str {
    "logistics.out_for_delivery"
}
