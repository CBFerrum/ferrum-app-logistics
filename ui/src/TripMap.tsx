// A trip on the map: its stops numbered in the order they are visited, the road between them once Maps drew it, each stop's
// planned arrival, and "Order the stops on the road" while the trip is still planned. The stops are always a list beside
// the map (the list is the keyboard and screen-reader path).

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams } from "react-router";
import { api, docPath, errorMessage, formatMoment, isolate, newKey, t } from "@ferrum/client";
import { Alert, Button, ButtonLink, EmptyState, LoadFailed, MapView, type MapLine, type MapMarker, PageHead, PageStack, StatusBadge, toast, type Tone, useShellTitle } from "@ferrum/kit";
import type { Row } from "./Home";

// TripStop.status as stored (packages/logistics/entities).
const STOP_TONES: Readonly<Record<string, Tone>> = { Pending: "neutral", Delivered: "green", Collected: "green", Failed: "red" };

/** A trip's stops in the order they are visited. */
export const stopsOf = (trip: Row): Row[] => (Array.isArray(trip.stops) ? [...(trip.stops as Row[])].sort((a, b) => Number(a.sequence ?? 0) - Number(b.sequence ?? 0)) : []);

const number = (v: unknown) => (v === null || v === undefined || v === "" ? NaN : Number(v));

/** The stops that have a place, numbered by their order, as markers. */
export function markersOfTrip(trip: Row): MapMarker[] {
  return stopsOf(trip).flatMap((s) => {
    const [lat, lng] = [number(s.latitude), number(s.longitude)];
    if (!Number.isFinite(lat) || !Number.isFinite(lng)) return [];
    return [{ id: String(s.id ?? s.sequence), lat, lng, label: `${String(s.sequence ?? "")}. ${String(s.address ?? "")}`, kind: "stop" as const, status: String(s.status ?? "Pending") }];
  });
}

/** The road Maps drew for the trip, as lines for the map; none until it has. */
export function linesOfTrip(trip: Row): MapLine[] {
  const shape = trip.lmap_shape as { shapes?: unknown; precision?: unknown } | null | undefined;
  const shapes = Array.isArray(shape?.shapes) ? shape.shapes.filter((x): x is string => typeof x === "string" && x !== "") : [];
  return shapes.map((polyline, i) => ({ id: `road-${i}`, polyline, precision: shape?.precision === 5 ? 5 : 6, kind: "route" }));
}

/** Whether the workspace has the connector: its fields are on the trip. */
export const connectorOn = (trip: Row) => "lmap_share" in trip;

/** "Order the stops on the road" is offered for a planned trip of our own fleet that has stops, where the connector is. */
export const canOptimise = (trip: Row) => connectorOn(trip) && trip.status === "Planned" && trip.carried_by !== "Carrier" && stopsOf(trip).length > 0;

export function TripMap() {
  const { id = "" } = useParams();
  useShellTitle(t("Trip on the map"));
  const nav = useNavigate();
  const qc = useQueryClient();
  const q = useQuery({ queryKey: ["logistics", "trip", id], queryFn: () => api.get<Row>(docPath("Trip", id)), refetchInterval: 30_000 });
  const order = useMutation({
    mutationFn: () => api.post<{ plan: string }>(docPath("Trip", id, "actions", "optimise"), {}, { idempotencyKey: newKey() }),
    onSuccess: (r) => {
      void qc.invalidateQueries({ queryKey: ["logistics", "trip", id] });
      void nav(`/day/${r.plan}`);
    },
    onError: (e) => toast(errorMessage(e), "error"),
  });
  if (q.isPending) return <PageStack><PageHead title={t("Trip on the map")} /></PageStack>;
  if (q.isError) return <PageStack><PageHead title={t("Trip on the map")} /><LoadFailed error={q.error} onRetry={() => void q.refetch()} /></PageStack>;
  const trip = q.data;
  const markers = markersOfTrip(trip);
  const stops = stopsOf(trip);
  const lacking = stops.length - markers.length;
  return (
    <PageStack>
      <PageHead
        title={isolate(String(trip.number ?? t("Trip")))}
        description={isolate(String(trip.date ?? ""))}
        actions={
          <>
            {canOptimise(trip) && (
              <Button variant="primary" loading={order.isPending} onClick={() => order.mutate()}>
                {t("Order the stops on the road")}
              </Button>
            )}
            <ButtonLink to={`/e/Trip/${id}`}>{t("Open the trip")}</ButtonLink>
          </>
        }
      />
      {lacking > 0 && <Alert tone="info">{lacking === 1 ? t("1 stop has no place on the map yet: its address is being found.") : t("{n} stops have no place on the map yet: their addresses are being found.", { n: lacking })}</Alert>}
      {markers.length === 0 ? <EmptyState title={t("Nothing to show on the map yet")}>{t("The stops appear here once they have a place.")}</EmptyState> : <MapView markers={markers} lines={linesOfTrip(trip)} />}
      {stops.length > 0 && (
        <ol className="drive-stops" aria-label={t("Stops in order")}>
          {stops.map((s) => (
            <li key={String(s.id ?? s.sequence)} className="drive-stop">
              <div className="drive-stop-head">
                <span className="drive-stop-no">{isolate(String(s.sequence ?? ""))}</span>
                <span className="drive-stop-text">
                  <span className="text-base font-medium">{isolate(String(s.address ?? ""))}</span>
                  {typeof s.lmap_planned_arrival === "string" && <span className="text-xs text-muted-foreground">{t("Planned arrival {time}", { time: formatMoment(s.lmap_planned_arrival, { timeStyle: "short" }) })}</span>}
                </span>
              </div>
              <StatusBadge value={String(s.status ?? "Pending")} tones={STOP_TONES} label={isolate(String(s.status ?? "Pending"))} />
            </li>
          ))}
        </ol>
      )}
    </PageStack>
  );
}
