// The parts of Home Assistant's frontend that the card uses.

import type { Connection, HassEntities, MessageBase } from "home-assistant-js-websocket";

interface Entity {
  entity_id: string;
  device_id?: string;
  platform: string;
  translation_key?: string;
}

export interface HomeAssistant {
  connection: Connection;
  states: HassEntities;
  entities: Record<string, Entity>;
  callService(domain: string, service: string, data: object, target: { entity_id?: string }): Promise<unknown>;
}

export interface Card extends HTMLElement {
  hass: HomeAssistant;
}

export interface CameraStream extends HTMLElement {
  muted: boolean;
}

/** Asks an ancestor for a value, see the Lit context protocol. */
export interface ContextRequest extends Event {
  callback(value: { connection?: Connection } | undefined, unsubscribe?: () => void): void;
}

export type WebRtcEvent = { type: "answer"; answer: string } | { type: "session" | "candidate" | "error" };

export type Subscribe = (
  callback: (event: WebRtcEvent) => void,
  message: MessageBase,
  options?: { resubscribe?: boolean },
) => Promise<() => Promise<void>>;

declare global {
  interface Window {
    customCards?: { type: string; name: string; description: string }[];
    loadCardHelpers(): Promise<{ createCardElement(config: object): Card }>;
  }
}
