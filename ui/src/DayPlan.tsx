// Planning a depot's day: pick the depot and the day, ask Maps to order every planned trip's stops on the road, and read
// what the plan would change (which stop moves from which trip to which, and what it could not place) before applying it.
// Applying is all or nothing: if the day changed since it was planned, nothing moves and the plan is made again.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useNavigate, useParams } from "react-router";
import { api, docPath, errorMessage, formatMoment, isolate, newKey, t, todayIso } from "@ferrum/client";
import { Alert, Badge, Button, ButtonLink, EmptyState, Field, LoadFailed, PageHead, PageStack, toast, useShellTitle } from "@ferrum/kit";
import { type Row, rows } from "./Home";
import { stopsOf } from "./TripMap";

export interface Move {
  stop: string;
  address: string;
  from: string;
  to: string;
  arrive: string | null;
}

interface Result {
  routes?: { vehicle: string; stops: { job: string; arrive?: string }[] }[];
  unassigned?: { job: string; reasons?: string[] }[];
}

const resultOf = (plan: Row): Result => (plan.result && typeof plan.result === "object" ? (plan.result as Result) : {});

/** What applying the plan would change: each stop the plan gives to another trip than the one it is on, with where it goes and
 *  when it would arrive. Stops that stay where they are are not listed. */
export function movesOf(plan: Row, trips: Row[]): Move[] {
  const held = new Map<string, { trip: Row; stop: Row }>();
  for (const trip of trips) for (const stop of stopsOf(trip)) held.set(String(stop.id), { trip, stop });
  const number = (id: string) => String(trips.find((trip) => trip.id === id)?.number ?? id);
  const out: Move[] = [];
  for (const route of resultOf(plan).routes ?? [])
    for (const s of route.stops) {
      const at = held.get(s.job);
      if (at && at.trip.id !== route.vehicle) out.push({ stop: s.job, address: String(at.stop.address ?? ""), from: number(String(at.trip.id)), to: number(route.vehicle), arrive: s.arrive ?? null });
    }
  return out;
}

/** The stops the plan could not place, with the reasons Maps gave. */
export function leftOut(plan: Row, trips: Row[]): { stop: string; address: string; reasons: string[] }[] {
  const address = new Map<string, string>();
  for (const trip of trips) for (const stop of stopsOf(trip)) address.set(String(stop.id), String(stop.address ?? ""));
  return (resultOf(plan).unassigned ?? []).map((u) => ({ stop: u.job, address: address.get(u.job) ?? u.job, reasons: u.reasons ?? [] }));
}

/** "Plan the day" chooses a depot and a day. */
export function DayStart() {
  useShellTitle(t("Plan the day"));
  const nav = useNavigate();
  const depots = useQuery({ queryKey: ["logistics", "depots"], queryFn: () => rows("Depot", [], { sort: "depot_name asc" }) });
  const [depot, setDepot] = useState("");
  const [day, setDay] = useState(todayIso());
  const plan = useMutation({
    mutationFn: () => api.post<{ plan: string }>(docPath("Depot", depot, "actions", "plan_day"), { date: day }, { idempotencyKey: newKey() }),
    onSuccess: (r) => void nav(`/day/${r.plan}`),
    onError: (e) => toast(errorMessage(e), "error"),
  });
  if (depots.isError) return <PageStack><PageHead title={t("Plan the day")} /><LoadFailed error={depots.error} onRetry={() => void depots.refetch()} /></PageStack>;
  const chosen = depot || String(depots.data?.[0]?.id ?? "");
  return (
    <PageStack>
      <PageHead title={t("Plan the day")} description={t("Maps orders the stops of every planned trip of a depot on the road, within their windows and what each vehicle carries.")} />
      {depots.data?.length === 0 ? (
        <EmptyState title={t("No depot yet")}>{t("Make a depot with its place on the map first.")}</EmptyState>
      ) : (
        <div className="stack">
          <Field label={t("Depot")} required>
            <select className="select" value={chosen} onChange={(e) => setDepot(e.target.value)}>
              {(depots.data ?? []).map((d) => (
                <option key={d.id} value={d.id}>
                  {isolate(String(d.depot_name ?? ""))}
                </option>
              ))}
            </select>
          </Field>
          <Field label={t("Day")} required>
            <input className="input" type="date" value={day} onChange={(e) => setDay(e.target.value)} />
          </Field>
          <div>
            <Button variant="primary" loading={plan.isPending} disabled={!chosen || !day} onClick={() => (depot ? plan.mutate() : (setDepot(chosen), plan.mutate()))}>
              {t("Plan the day")}
            </Button>
          </div>
        </div>
      )}
    </PageStack>
  );
}

/** A day plan: waiting for Maps, failed with its reason, or ready with what it would change. */
export function DayPlan() {
  const { id = "" } = useParams();
  useShellTitle(t("Day plan"));
  const qc = useQueryClient();
  const q = useQuery({
    queryKey: ["logistics", "day-plan", id],
    queryFn: async () => {
      const plan = await api.get<Row>(docPath("DayPlan", id));
      const trips = Object.keys((plan.versions as Record<string, string> | null) ?? {});
      return { plan, trips: await Promise.all(trips.map((trip) => api.get<Row>(docPath("Trip", trip)))) };
    },
    refetchInterval: (query) => (query.state.data?.plan.status === "Queued" ? 2000 : false),
  });
  const apply = useMutation({
    mutationFn: () => api.post<Record<string, unknown>>(docPath("DayPlan", id, "actions", "apply_plan"), {}, { idempotencyKey: newKey() }),
    onSuccess: () => {
      toast(t("The plan is applied."));
      void qc.invalidateQueries({ queryKey: ["logistics"] });
    },
    onError: (e) => toast(errorMessage(e), "error"),
  });
  const head = <PageHead title={t("Day plan")} actions={<ButtonLink to="/day">{t("Plan another day")}</ButtonLink>} />;
  if (q.isPending) return <PageStack>{head}</PageStack>;
  if (q.isError) return <PageStack>{head}<LoadFailed error={q.error} onRetry={() => void q.refetch()} /></PageStack>;
  const { plan, trips } = q.data;
  if (plan.status === "Queued") return <PageStack>{head}<p role="status">{t("Waiting for Maps to plan it…")}</p></PageStack>;
  if (plan.status === "Failed") return <PageStack>{head}<Alert tone="error">{t("Maps could not plan it: {why}", { why: isolate(String(plan.error ?? "")) })}</Alert></PageStack>;
  const moves = movesOf(plan, trips);
  const out = leftOut(plan, trips);
  return (
    <PageStack>
      {head}
      <p className="text-sm text-muted-foreground">
        {isolate(String(plan.plan_date ?? ""))} · {plan.matrix === "Road" ? t("Travel times are the road's") : t("Travel times are estimates: no router answered")}
      </p>
      {plan.status === "Applied" && <Alert tone="success">{plan.applied_at ? t("Applied {time}", { time: formatMoment(String(plan.applied_at), { timeStyle: "short" }) }) : t("Applied")}</Alert>}
      <h2 className="text-base font-medium">{t("What it changes")}</h2>
      {moves.length === 0 ? (
        <p>{t("No stop changes trip: only their order.")}</p>
      ) : (
        <ul className="stack" aria-label={t("Stops that change trip")}>
          {moves.map((m) => (
            <li key={m.stop}>{t("{address}: from {from} to {to}", { address: isolate(m.address), from: isolate(m.from), to: isolate(m.to) })}</li>
          ))}
        </ul>
      )}
      {out.length > 0 && (
        <Alert tone="warning">
          {t("Not placed: {list}", { list: isolate(out.map((u) => `${u.address} (${u.reasons.join(", ") || t("no reason given")})`).join("; ")) })}
        </Alert>
      )}
      {plan.status === "Ready" && (
        <div className="flex flex-wrap gap-2">
          <Button variant="primary" loading={apply.isPending} onClick={() => apply.mutate()}>
            {t("Apply the plan")}
          </Button>
          <Badge tone="neutral">{t("All or nothing")}</Badge>
        </div>
      )}
    </PageStack>
  );
}
