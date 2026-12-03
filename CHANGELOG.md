# Changelog

## 0.7.1

Package `logistics` 0.10.1. Written from the final packet, not yet built.

- **Fleet Costs is a dispatcher's report.** It answers every vehicle's cost, so a driver is refused it (`logistics_it`: `fleet_costs_is_refused_to_a_driver`).
- **A driver's erasure takes the positions of their proofs.** A trigger of the package's own (`sql/001_proof_position.sql`) empties the latitude and longitude of the proofs of a driver whose address the erasure emptied; the proof's outcome, time and signature stay (`proof_it`: `erasing_a_driver_empties_the_positions_of_their_proofs`).
- **A stop's place goes with its contact.** The stop's latitude and longitude are declared for erasure with its contact email and phone (needs a platform that takes decimals in `personal_data`; `load_it`: `erasing_a_stops_contact_empties_its_coordinates`).

## 0.7.0

Package `logistics` 0.10.0, new connector package `logistics_maps` 0.1.0 (app `logistics-maps`, `connectors/maps/app.yaml`, needs Logistics 0.7 and Maps 0.1). Without Maps nothing changes: the stops keep their straight-line order. Written and checked on frozen copies as the CHANGELOG's last lines say.

- **A stop's place found from its address.** A stop with no latitude and longitude is asked of Maps once for its address (the save never waits for Maps and never fails because of it); the answer is applied when it arrives, only if the stop is still waiting for that very request, so a newer address wins. A place a person typed is never asked for or overwritten.
- **Order the stops on the road, or plan the day.** `optimise` on a planned trip and `plan_day` on a depot put the trip, or every planned trip of the depot that day, to Maps as a route plan: each trip a vehicle from the depot and back within its opening hours, each stop a job in its window with its weight, volume and pallets against the vehicle's three capacities. The answer is copied onto a Day Plan, which a dispatcher reads, and `apply_plan` applies it all or nothing: every trip must still be planned and as it was planned, the delivery notes are locked in order of their id, stops leave their old trip before they join the new one so each trip's own checks see the day, and a refusal takes all of it back.
- **Customers follow their delivery.** Where the depot says so and a tracker is on (the driver's phone or the vehicle's unit, the fresher where both are), dispatch opens one Maps share with a link for each stop; the customer is told once that it is out, now with the link and an arrival time (planned arrival half an hour either side), and a proof ends that stop's link (a refused, damaged or not-home stop is skipped, with no word).
- **Priced by the roads.** Where the router answered for the roads, a completed trip's cost is its road kilometres at the vehicle's rate; an estimate never prices a trip.
- **Interface.** A trip on the map, with its stops numbered in order and the road drawn; Order the Stops on the Road on a planned trip; Plan the Day, which shows which stops would change trip before it is applied; a driver's phone sharing, switched on only with the words read first.
- Tests: `maps_it` (Maps booted beside Logistics with a provider stand-in and no router); the other suites leave the connector out of their catalogs.

## 0.6.0

Package `logistics` 0.9.0. Needs ERP with accounting `^0.4` (a completed trip's cost is posted through its declared operation). Interface: the driver's page records a stop through the trip's operation, `ui/dist` rebuilt. The new labels are not yet in the Arabic and Hindi name catalogs: they show in English until the next interface build.

- **Every action says what it promises.** Each action (`logistics.vehicle.serviced`, and `plan_route`, `record_weight`, `dispatch`, `complete`, `cancel_trip`, `record_proof` and `post_cost` on a trip) carries a contract: its effect, what it returns and what "done" means.
- **A stop's proof is one operation.** `record_proof` on a trip makes the proof, marks the stop, and puts a collection's goods back in stock by submitting its return note, in one commit; the answer says which. No role may create a `ProofOfDelivery` and a direct create is refused. The driver's page, a dispatcher and an agent all call it; a proof kept on a phone before this release is sent the new way.
- **A vehicle's service history.** `VehicleService` keeps what was done to a vehicle (a service, repair or inspection) with its reading, cost, supplier and bill. "It Was Serviced" writes its row and moves the vehicle's readings in one commit; a service is never made by hand. Fleet Costs shows each vehicle's service cost.
- **A completed trip's cost reaches the books, once.** Logistics Settings name, for each company, the freight account and the fleet costs applied account; with posting switched on, completing a trip (or "Post Its Cost" later) posts one submitted journal entry through ERP's declared operation, once per trip. A refusal by the books (a closed period) leaves the trip completed and says why. Off until an administrator switches it on.
- **Fuel-card lines loaded once each.** A vehicle holds a fuel card; a statement line names the card and finds its vehicle; the statement's own reference keeps a line once, by import or by the described (off) connection `logistics_fuel_cards`; the odometer still never goes back, and a loaded line is kept as it came.
- **A trip given to an outside carrier.** A trip may be carried by a supplier instead of a vehicle and driver of ours, with a reference and the freight agreed. Dispatch writes the carrier on its delivery notes and refuses a disabled one; a dispatcher records its stops; its cost is the freight agreed, posted as owed to the carrier.
- **Loads by volume and pallets, stop times and contacts.** Vehicles may state a volume and pallets; items their volume and units to a pallet; a stop's volume and pallets come from its goods like its weight, and dispatch refuses a load over a stated capacity. Depots state their hours and the minutes a stop takes; a stop may name a contact, whose details are erased on request.
- **The customer is told.** A stop's customer (its contact, else the customer's own address) is told once that the trip is out and once that the stop was delivered, by message templates a workspace edits, sent through the platform.
- Tests: `contracts_it`, `proof_it`, `service_it`, `books_it`, `fuel_it`, `carrier_it`, `load_it`, `notify_it`; the existing suites register Logistics as the server does, `hooks.app("logistics", …)`.

## 0.5.0

No database or interface change. Needs Ferrum 0.4.0 (apps' upkeep runs one workspace at a time, on whichever replica is free).

- **Upkeep is one workspace's.** `maintenance(k, tenant)` and `maintenance_on(k, tenant, today)` mark that workspace's services due; they
  no longer list workspaces or check for the package.

## 0.4.4

Needs the same platform as 0.4.3. A vehicle, a driver or a note is no longer given to two trips by requests at the
same moment: each check read the other trips and then wrote, and nothing kept two requests from both reading
"free" (fifty at once dispatched up to 24 trips of one vehicle on one day, and saved up to 33 trips with one note).

- **Vehicles and drivers.** The database holds a vehicle, and a driver, to one dispatched trip on a day: two
  exclusion constraints on Trip, whoever writes. The one of two dispatched together that commits second is told
  "The vehicle (or driver) is out on another trip that day"; one dispatched later is still told which trip is out.
- **Delivery and return notes.** Saving a trip locks each of its notes before looking for another open trip with
  it, so trips saved with one note at the same moment take turns: one has it, and the rest are told which trip does.
- `tests/double_booking_it.rs` makes fifty of each request at the same moment, each in its own transaction.

## 0.4.3

Needs the same platform as 0.4.2. No database change. Interface only, `ui/dist` rebuilt with Ferrum-Frontend `06bd1a2`.

- A proof kept on the phone always has its signature field (a picture or none): the shape of proofs kept before
  0.3.2 is gone, as no phone holds one. Sending stops only when the server cannot be reached (no server says
  `ui_outdated`).
- The two routes to the screens apps no longer have (`apps/:app/settings`, `x/:app/:page`) are gone.
- The page starts through the frontend's `mountApp`, which keeps lists fresh for 30 seconds (Logistics said 5); the
  interface lint has no baseline file any more.

## 0.4.2

Rebuilt with Ferrum-Frontend 9e7190c, the design system as tuned after the landed build was reviewed. The left menu's icons are chosen so that none repeats on more than three rows and each fits its row; their drawings load beside the first page instead of inside it, so the page starts lighter; a row that scrolls sideways fades at the edge where there is more, in every browser and with reduced motion; a printed record leaves out empty fields and keeps its totals with the table; menus and popovers sit inside the page's landmarks for assistive technology; a selection bar folds what does not fit into More on a narrow screen. Nothing else changes.

## 0.4.1

The interface follows the upgraded design system, rebuilt with Ferrum-Frontend 76c4fad. Text uses the kit's type roles (nothing under 12px) and controls its height tokens; loading shows skeletons shaped like what is coming; empty, no matches, denied, offline and failed are told apart; status colours come from stored state ids. The interface check now runs the UI lint against an empty baseline. The home is rebuilt on the kit's work-home pattern: one page title, the main action as a button, queues with their counts, status at its natural width; its other own pages follow the same anatomy.

## 0.4.0

Goods without a weight are not taken as weighing nothing (Ferrum's closure review, FEO-008).

- A stop whose goods include items with no Weight (kg) is marked Weight Unknown, naming them, and its trip too; before, those items counted as nothing towards the load a vehicle is checked against.
- Such a trip is not dispatched until its load is weighed and recorded (Record the Weighed Load: the weight, where and how it was weighed; who and when are kept on the trip). Dispatch then checks the vehicle against what it weighed. A weighing is of the stops it weighed: changed, the trip is weighed again. One lighter than the goods whose weight is known is refused. Drivers do not record it.
- Today's trips show a planned trip whose weight is unknown and not yet weighed.
- The vehicle's capacity and the load read as numbers in the refusal ("carries 100 kg").

Built with Ferrum-Frontend 833854a.

## 0.3.12

The reports it defines in code (their titles and parameters) have names in Arabic and Hindi too, with its models' and manifest's (121 each in ui/src/locales/names). Translated by the model, to be reviewed by native speakers.

## 0.3.11

Rebuilt with Ferrum-Frontend 43d7779: the names of its models, fields and manifest in Arabic and Hindi (118 each in ui/src/locales/names, which the platform serves to every page of the workspace, so a record's labels, the launcher and the bar read in the person's language), and the sentences its pages still showed in English (split around a link or a figure, built in code from a template or word by word) whole and translated (48 words each in ui/src/locales). Translated by the model, to be reviewed by native speakers.

## 0.3.10

Rebuilt with Ferrum-Frontend 046a3a2: the sentences its pages built in code (counts, dates, what a toast or a screen reader says) go through t() too, as whole sentences where code chose a word, and carry built-in Arabic and Hindi (38 words each in ui/src/locales, translated by the model and to be reviewed by native speakers).

## 0.3.9

The assistant knows what its records mean in its pages (contributes.shell.assistant): their states, what counts and where figures come from, with questions it suggests asking there. Personal and health details are in field groups: Driver.licence_number (identity). Every role that read or wrote them is granted the group, so people see what they saw, and an AI provider gets them only where the workspace's egress policy allows the group.

## 0.3.8

Rebuilt with Ferrum-Frontend 389b2af: its own words carry built-in Arabic and Hindi (37 words each, ui/src/locales, translated by the model and to be reviewed by native speakers), fetched for the page's language only. The labels it keeps in objects, its dialogs, its page titles and the words it keeps in variables go through t() as well, and the names and sizes it shows as they are keep their order right to left. Its pages are drawn once their words are in, and its entry carries only the parts of the kit it uses.

## 0.3.7

Rebuilt with Ferrum-Frontend 1f5981d: an action's link, code or token shown once is kept in a dialog to copy, and on a page that reads right to left, English left untranslated keeps its own order. Its own words go through the kit's t() (22 places), so a workspace's own words for its language reach them, and Admin, Interface words lists them under it (dist/words.json).

## 0.3.6

Rebuilt with Ferrum-Frontend 8a1c2e7: a workspace's own words for its interface (Admin, Interface words) reach its pages as they load; an attachment field that holds a picture shows it; and a value another record already has is said so, where the form said the record had been changed by someone else.

## 0.3.5

Rebuilt with Ferrum-Frontend 9d80f4f: right to left, its pages mirror as they read (icons that point along the line, margins and alignment by the line's start and end, arrow keys along it), and the records pages' words are in Arabic and Hindi.

## 0.3.4

A stop's weight from its goods. Logistics adds Weight (kg) to ERP's items, and a stop naming a
delivery note (or a return note) with no weight typed takes the sum of its lines' quantities at
their items' weights, worked out on the server when the trip is saved. A weight typed stays as
typed. Dispatch's load check then rests on the goods, not only on what was typed (found on the 7
November walk: a stop made without its weight read 0 kg).

## 0.3.3

Rebuilt with Ferrum-Frontend 204b713: a new record's box whose default is 1 shows ticked, as it is saved.

## 0.3.2

- The driver's proof dialog takes a signature drawn on the screen, as well as or instead of a photo.
  It is kept on the phone with the proof, sent with it (stored once, as a PNG), and is the proof's
  Signature. A delivery or collection needs one or the other.
- From the 7 November walk: today's trips on the home link to Fleet Costs, and a trip's cost, a
  vehicle's next service day and its reading are shown formatted ("Cost 223.20", not "223.2").

## 0.3.1

Found walking it in a browser on 7 November.

- A stop's Return Note offers only return delivery notes, and its Delivery Note only those that
  are not, and each is refused on save otherwise.
- A proof saved with a connection says "Proof saved."; "A proof kept on this phone was sent."
  is said only of proofs that waited.
- Rebuilt with Ferrum-Frontend 6cfda39: an action's refusals on another record's rows show in its
  dialog, and an action with a confirmation and parameters asks once.

## 0.3.0

A driver's page that works without a connection (FERRUM-INDUSTRY-009).

- The page opens offline under the app's own worker (`/logistics/sw.js`, adapted from Point of
  Sale's), from the day's trips kept on the phone under the workspace's offline lease; what the
  lease no longer covers is forgotten at start.
- Proofs are recorded on the page itself: what happened, who took or handed over the goods, a photo
  of the goods or the signature, and a note. Each is kept on the phone for the driver alone, with
  when it happened, and sent when the server can be reached: oldest first, its photo stored once,
  its record safe to send twice. One the server refuses stays with its reason until discarded.
- Proofs say when they happened (`happened_at`): not later than now, with five minutes' grace for a
  phone's clock, nor before the trip went out. A stop's time and whether it is late go by it, on
  the workspace's clock at that moment.

## 0.2.0

Windows, collections and the fleet's running costs (FERRUM-INDUSTRY-009).

- A stop delivers or collects. A collection brings goods back with ERP's return delivery note for
  them, in draft until the goods are collected; proving the stop collected submits the note. A
  return note is one stop of one open trip.
- A stop may have a window, `HH:MM` to `HH:MM`. Ordering the stops goes by when the windows open,
  nearest first among those opening together. A stop proved after its window closed, on the
  workspace's clock, is marked late. A dispatched trip's windows may still move.
- A completed trip frees its vehicle and driver for another trip that day (tested).
- Vehicles have a cost per km: a completed trip's cost is its distance at that rate.
- Fuel logs: litres, cost and the odometer, which never goes back and moves the vehicle's reading
  on.
- Services due by the day or every so many kilometres; "It Was Serviced" records the reading and
  the next day; upkeep marks services falling due by the day.
- Fleet Costs: each vehicle's completed trips, distance and cost, and its fuel, kilometres by the
  odometer and litres per 100 km, over a range of days.
- Today's trips show their cost once completed, and the vehicles due a service. A driver's stops
  show their window and whether they deliver or collect, and link to logging fuel. Pages take the
  workspace's day, not UTC's. Built with Ferrum-Frontend b39fffb.
- The drivers' endpoint defaults to the workspace's day.

## 0.1.6

Rebuilt with Ferrum-Frontend d350579: its pages show times on the workspace's clock, naming the zone when it is not the browser's, a draft numbered on submit is headed as a draft, and a record of an app that is not installed says so.

## 0.1.5

Rebuilt with Ferrum-Frontend 20d08e5: a record page reads an empty number or check as the server does, so an action whose condition needs one shows, and a workspace's settings open as their one record.

## 0.1.4

Rebuilt with Ferrum-Frontend ae13c69: in a workflow state that names what may change, the other fields show read-only, and the fields the state needs show required.

## 0.1.3

Personal-data requests find a driver by email, phone number or name; erasure blanks their name, contact details and licence, and their trips keep the anonymized driver (Ferrum's FERRUM-PRIVACY-002).

## 0.1.2

Rebuilt with Ferrum-Frontend daeadda: after an action runs, a record page shows what the action said it did rather than only that it is done.

## 0.1.1

Rebuilt with Ferrum-Frontend 89b7cc7: a field's label names its control for assistive technology, and a record whose title is a link shows that record's title, not its id.

## 0.1.0

Logistics and fleets (FERRUM-INDUSTRY-009).

- Depots, vehicles with their capacity, and drivers with their licences.
- Trips from submitted delivery notes, a note on one open trip at a time; stops ordered nearest
  first from the depot, with a straight-line distance.
- Dispatching checks the vehicle, its load, the driver's licence on the day, and that neither is
  out on another trip; the notes carry the vehicle.
- Proof of delivery by the trip's driver, once a stop, with who took the goods and a signature or a
  photo; completing and cancelling.
- Its own interface at `/logistics/`: today's trips, and a driver's stops.
