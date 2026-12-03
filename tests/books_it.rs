//! A completed trip's cost reaches the books, once (logistics-4), against a real PostgreSQL
//! (`FERRUM_LOGISTICS_TEST_DATABASE_URL`; reset first): off until the settings say so; then one submitted journal
//! entry charges the cost to the freight account against the fleet costs applied account, through ERP's declared
//! operation; completing twice, or posting a posted trip, posts once; a refusal by the books leaves the trip completed
//! and says why; a later post takes another date; two posts at once make one entry; and who may post.

mod common;

use common::{W, dec, run, uid};
use ferrum_kernel::Error;
use ferrum_kernel::capability::Invocation;
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn a_trips_cost_in_the_books() {
    run(scenario());
}

async fn scenario() {
    let w = W::boot("books").await;
    let dispatcher = w.user("desk", "Fleet Dispatcher").await;
    let dan = w.user("dan", "Driver").await;
    let company = w.company("Books Freight", "BF").await;
    let (freight, applied) = (w.account(company, "Freight and Forwarding").await, w.account(company, "Manufacturing Overheads Absorbed").await);
    let f = w.fleet(&dispatcher, "dan").await;
    let entries = || async { w.list("JournalEntry", json!({"company": company.to_string()})).await.len() };
    let trip_on = |date: &'static str, with_company: bool| {
        let (w, dispatcher, f) = (&w, &dispatcher, &f);
        async move {
            let extra = if with_company { json!({"date": date, "company": company.to_string()}) } else { json!({"date": date}) };
            let trip = w.trip(dispatcher, f, extra).await;
            w.out_and_proved(dispatcher, trip).await;
            trip
        }
    };
    let close_month_of = |day: &'static str| {
        let (k, tenant) = (w.k.clone(), w.tenant);
        async move {
            let day: chrono::NaiveDate = day.parse().unwrap();
            let mut tx = k.db.tenant_tx(tenant).await.unwrap();
            let closed = sqlx::query(
                "update accounting_period set status = 'closed' where tenant_id = $1 and company_id = $2 and $3 between period_start and period_end",
            )
            .bind(tenant)
            .bind(company)
            .bind(day)
            .execute(&mut *tx)
            .await
            .unwrap();
            assert_eq!(closed.rows_affected(), 1, "the month of {day} has its accounting period");
            tx.commit().await.unwrap();
        }
    };

    // off_by_default_nothing_is_posted
    let first = trip_on("2026-11-10", true).await;
    let done = w.act(&dispatcher, first, "complete").await.expect("completed");
    assert!(dec(&done["cost"]) > 0.0 && done["cost_entry"].is_null() && done["cost_not_posted"].is_null(), "{done}");
    assert_eq!(entries().await, 0, "no settings: nothing in the books");

    // a_completed_trip_posts_its_cost
    w.insert(
        &w.admin,
        "LogisticsSettings",
        json!({"post_trip_costs": true, "cost_accounts": [{"company": company.to_string(), "freight_account": freight.to_string(), "applied_account": applied.to_string()}]}),
    )
    .await;
    let second = trip_on("2026-11-11", true).await;
    let done = w.act(&dispatcher, second, "complete").await.expect("completed and posted");
    let cost = dec(&done["cost"]);
    assert!(done["cost_entry"].is_string(), "the cost is posted: {done}");
    let entry = w.get("JournalEntry", uid(&done["cost_entry"])).await;
    assert_eq!(
        (entry["docstatus"].as_i64(), dec(&entry["total_debit"]), dec(&entry["total_credit"])),
        (Some(1), cost, cost),
        "one submitted entry for the whole cost"
    );
    let lines = entry["accounts"].as_array().unwrap();
    let on = |account: Uuid| lines.iter().find(|l| l["account"] == json!(account.to_string())).cloned().unwrap_or_else(|| panic!("no line on {account}"));
    assert_eq!((dec(&on(freight)["debit"]), dec(&on(applied)["credit"])), (cost, cost), "freight debited, fleet costs applied credited");
    assert_eq!(w.get("Trip", second).await["cost_entry"], done["cost_entry"], "the trip names it");
    assert_eq!(entries().await, 1);

    // complete_twice_posts_once and post_cost_after_complete_does_not_post_again
    let third = trip_on("2026-11-12", true).await;
    let complete = |trip: Uuid, key: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let inv = Invocation::new("logistics.trip.complete", json!({"id": trip.to_string()})).key(key);
        async move { k.invoke(&who, inv).await }
    };
    let one = complete(third, "c1").await.expect("completed");
    let again = complete(third, "c1").await.expect("repeated");
    assert!(!one.repeated && again.repeated);
    assert_eq!(entries().await, 2, "one more entry, not two");
    let r = w.act(&dispatcher, third, "post_cost").await;
    assert!(matches!(r, Err(Error::Invalid(_) | Error::Validation(_))), "a posted trip is not posted again: {r:?}");
    assert_eq!(entries().await, 2);

    // a_closed_period_leaves_the_trip_completed_and_nothing_posted
    let fourth = trip_on("2026-09-15", true).await;
    close_month_of("2026-09-15").await;
    let done = w.act(&dispatcher, fourth, "complete").await.expect("completed all the same");
    let why = done["cost_not_posted"].as_str().unwrap_or_else(|| panic!("it says why: {done}")).to_string();
    assert!(why.to_lowercase().contains("closed") && done["cost_entry"].is_null(), "{done}");
    let trip = w.get("Trip", fourth).await;
    assert_eq!((trip["status"].as_str(), trip["cost_entry"].is_null(), trip["cost_not_posted"].as_str()), (Some("Completed"), true, Some(why.as_str())));
    assert_eq!(entries().await, 2, "no half entry");

    // post_cost_later_posts_with_another_date
    let post = |trip: Uuid, date: &str, key: &str| {
        let (k, who) = (w.k.clone(), dispatcher.clone());
        let inv = Invocation::new("logistics.trip.post_cost", json!({"id": trip.to_string(), "params": {"posting_date": date}})).key(key);
        async move { k.invoke(&who, inv).await }
    };
    let late = post(fourth, "2026-10-05", "p1").await.expect("posted on an open day");
    assert_eq!(entries().await, 3);
    let trip = w.get("Trip", fourth).await;
    assert!(
        trip["cost_not_posted"].is_null() && trip["cost_entry"].as_str() == late.result["id"].as_str(),
        "the reason is cleared and the entry named: {trip:?}"
    );

    // a_posted_trip_is_not_posted_again: asked again, nothing is made and the trip says why
    let twice = w.act(&dispatcher, fourth, "post_cost").await;
    assert!(twice.is_err(), "a posted trip is not posted again: {twice:?}");
    assert_eq!(entries().await, 3, "no second entry");

    // a_trip_without_a_company_is_not_posted, and a_driver_cannot_post
    let fifth = trip_on("2026-11-13", false).await;
    let done = w.act(&dispatcher, fifth, "complete").await.expect("completed");
    assert!(done["cost_entry"].is_null(), "{done}");
    let r = w.act(&dispatcher, fifth, "post_cost").await;
    assert!(format!("{r:?}").contains("no company"), "post_cost says why it cannot: {r:?}");
    let r = w.k.run_action(&dan, "Trip", fifth, "post_cost", Value::Null).await;
    assert!(matches!(r, Err(Error::Forbidden(_))), "{r:?}");
    assert_eq!(entries().await, 3);

    // two_post_costs_at_once_make_one_entry: both wait behind the trip's row; the one that follows finds it posted
    let sixth = trip_on("2026-09-20", true).await;
    w.act(&dispatcher, sixth, "complete").await.expect("completed, refused by the books");
    assert_eq!(entries().await, 3);
    let mut hold = w.k.db.tenant_tx(w.tenant).await.unwrap();
    let me: i32 = sqlx::query_scalar("select pg_backend_pid()").fetch_one(&mut *hold).await.unwrap();
    sqlx::query("select id from e_trip where tenant_id = $1 and id = $2 for update").bind(w.tenant).bind(sixth).fetch_one(&mut *hold).await.unwrap();
    let racers: Vec<_> = ["r1", "r2"]
        .into_iter()
        .map(|key| {
            let (k, who) = (w.k.clone(), dispatcher.clone());
            let inv = Invocation::new("logistics.trip.post_cost", json!({"id": sixth.to_string(), "params": {"posting_date": "2026-10-06"}})).key(key);
            tokio::spawn(async move { k.invoke(&who, inv).await })
        })
        .collect();
    w.blocked_behind(me, 2).await;
    hold.commit().await.unwrap();
    let mut won = 0;
    for r in racers {
        won += r.await.unwrap().is_ok() as i32;
    }
    assert_eq!((won, entries().await), (1, 4), "one entry for the trip");
}
