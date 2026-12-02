// A driver's phone sharing where it is, while the page is open: the position is watched and sent to Maps in batches (every 30
// seconds, or at 10 points). Points wait in memory while the connection is away, those older than a day are dropped, and a 409
// (sharing was switched off) stops it and empties the queue. Nothing is kept on the phone beyond the open page. The words the
// driver reads before switching on, and which switch they may press, are Maps' (its consent text and its version).

import { useEffect, useState } from "react";
import { ApiError, api } from "@ferrum/client";

export interface Consent {
  text: string;
  version: number;
}

export interface Fix {
  lat: number;
  lng: number;
  at: string;
  accuracy_m?: number;
  speed_mps?: number;
  heading?: number;
}

const DAY_MS = 24 * 3600 * 1000;
const BATCH = 10;
const EVERY_MS = 30_000;

/** The points still worth sending: none older than a day. */
export const fresh = (queue: Fix[], now = Date.now()) => queue.filter((p) => now - Date.parse(p.at) < DAY_MS);

/** What the switch asks of Maps: switching on carries the version of the words the person read, so none can be switched on
 *  without them; switching off asks nothing. */
export function switchParams(on: boolean, consent: Consent | null): { on: boolean; consent_version?: number } {
  if (!on) return { on: false };
  if (!consent) throw new Error("Sharing is switched on after reading what it means.");
  return { on: true, consent_version: consent.version };
}

/** Whether the person may press "share": their phone is set up and they have the words in front of them. */
export const mayShare = (tracker: string | null, consent: Consent | null) => tracker !== null && consent !== null && consent.text.trim() !== "";

export type Watching = "off" | "watching" | "unsupported" | "denied";

/** Watches and sends while `on`; `stopped` is told when the server says sharing is off. */
export function useSharing(tracker: string, on: boolean, stopped: () => void): { state: Watching; queued: number } {
  const [state, setState] = useState<Watching>("off");
  const [queued, setQueued] = useState(0);
  useEffect(() => {
    if (!on) {
      setState("off");
      return;
    }
    if (!("geolocation" in navigator)) {
      setState("unsupported");
      return;
    }
    let queue: Fix[] = [];
    let over = false;
    const send = async () => {
      queue = fresh(queue);
      if (over || queue.length === 0) return setQueued(queue.length);
      const batch = queue.splice(0, 100);
      try {
        await api.post("/api/app/maps/positions", { tracker, points: batch });
      } catch (e) {
        if (e instanceof ApiError && e.status === 409) {
          over = true;
          queue = [];
          stopped();
        } else queue = [...batch, ...queue];
      }
      setQueued(queue.length);
    };
    const watch = navigator.geolocation.watchPosition(
      (p) => {
        queue.push({ lat: p.coords.latitude, lng: p.coords.longitude, at: new Date(p.timestamp).toISOString(), accuracy_m: p.coords.accuracy, speed_mps: p.coords.speed ?? undefined, heading: p.coords.heading ?? undefined });
        setQueued(queue.length);
        if (queue.length >= BATCH) void send();
      },
      (e) => setState(e.code === 1 ? "denied" : "watching"),
      { enableHighAccuracy: true, maximumAge: 10_000 },
    );
    setState("watching");
    const timer = setInterval(() => void send(), EVERY_MS);
    return () => {
      navigator.geolocation.clearWatch(watch);
      clearInterval(timer);
    };
  }, [tracker, on, stopped]);
  return { state, queued };
}
