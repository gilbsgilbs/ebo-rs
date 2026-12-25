// Live video of the robot with a joystick and buttons over it.

import type { Connection } from "home-assistant-js-websocket";
import type { CameraStream, Card, ContextRequest, HomeAssistant, Subscribe } from "./home-assistant";

interface Config {
  entity: string;
}

// A movement outlasts the interval, so driving is smooth, and the robot stops
// by itself soon after the browser goes silent.
const INTERVAL_MS = 50;
const MOVE_MS = 400;
const DEAD_ZONE = 0.12;
const LEFT_HANDED = "ebo-rs-left-handed";
const KEYS: Record<string, readonly [turn: number, forward: number]> = {
  ArrowUp: [0, 1],
  ArrowDown: [0, -1],
  ArrowLeft: [-1, 0],
  ArrowRight: [1, 0],
};
const ACTIONS = [
  ["dock", "button", "press"],
  ["undock", "button", "press"],
  ["photo", "button", "press"],
  ["record", "switch", "toggle"],
] as const;

const TEMPLATE = `
  <style>
    :host { display: block; position: relative; }
    :host(:fullscreen) {
      display: grid; align-content: center; background: black; --video-max-height: 100vh;
      --ha-card-background: black; --ha-card-border-width: 0; --ha-card-border-radius: 0;
    }
    #pad {
      position: absolute; right: 5%; bottom: 7%; width: clamp(96px, 26%, 180px); aspect-ratio: 1;
      border-radius: 50%; background: rgb(0 0 0 / 35%); border: 2px solid rgb(255 255 255 / 60%);
      box-sizing: border-box; touch-action: none; cursor: grab;
    }
    #pad:focus-visible { outline: 3px solid var(--primary-color); }
    #knob {
      position: absolute; left: 30%; top: 30%; width: 40%; height: 40%; border-radius: 50%;
      background: rgb(255 255 255 / 85%); pointer-events: none;
    }
    #buttons {
      position: absolute; left: 3%; bottom: 7%; display: grid; grid-template-columns: repeat(3, auto); gap: 8px;
    }
    :host([left-handed]) #pad { left: 5%; }
    :host([left-handed]) #buttons { left: auto; right: 3%; }
    #swap { position: absolute; right: 3%; top: 3%; opacity: 0.6; }
    button {
      width: 40px; height: 40px; border: 0; border-radius: 50%; cursor: pointer;
      color: white; background: rgb(0 0 0 / 45%);
    }
    button[aria-pressed="true"], button:disabled { background: var(--primary-color); }
    button[aria-pressed="true"] ha-icon:first-child, button[aria-pressed="false"] ha-icon:last-child { display: none; }
    #talk[aria-pressed="true"], #record[aria-pressed="true"] { background: var(--error-color); }
    :host([docked]) #dock, :host(:not([docked])) #undock { display: none; }
    button:focus-visible { outline: 3px solid var(--primary-color); }
  </style>
  <div id="video"></div>
  <div id="buttons">
    <button id="listen" aria-label="Listen" title="Listen" aria-pressed="false"><ha-icon icon="mdi:volume-off"></ha-icon><ha-icon icon="mdi:volume-high"></ha-icon></button>
    <button id="talk" aria-label="Talk" title="Talk" aria-pressed="false"><ha-icon icon="mdi:microphone-off"></ha-icon><ha-icon icon="mdi:microphone"></ha-icon></button>
    <button id="fullscreen" aria-label="Fullscreen" title="Fullscreen" aria-pressed="false"><ha-icon icon="mdi:fullscreen"></ha-icon><ha-icon icon="mdi:fullscreen-exit"></ha-icon></button>
    <button id="dock" aria-label="Dock" title="Dock"><ha-icon icon="mdi:home-import-outline"></ha-icon></button>
    <button id="undock" aria-label="Undock" title="Undock"><ha-icon icon="mdi:home-export-outline"></ha-icon></button>
    <button id="photo" aria-label="Photo" title="Photo"><ha-icon icon="mdi:camera"></ha-icon></button>
    <button id="record" aria-label="Record" title="Record" aria-pressed="false"><ha-icon icon="mdi:record"></ha-icon><ha-icon icon="mdi:stop"></ha-icon></button>
  </div>
  <button id="swap" aria-label="Swap sides" title="Swap sides"><ha-icon icon="mdi:swap-horizontal"></ha-icon></button>
  <div id="pad" tabindex="0" role="application" aria-label="Drive the robot with the arrow keys"><div id="knob"></div></div>`;

/** The first element with this name, inside shadow roots too. */
function find(root: ShadowRoot, name: string): Element | undefined {
  for (const element of root.querySelectorAll("*")) {
    if (element.localName === name) return element;
    const inside = element.shadowRoot && find(element.shadowRoot, name);
    if (inside) return inside;
  }
  return undefined;
}

/**
 * The connection, except that the browser plays the sound and the picture of the video
 * independently. It would delay the picture to keep them together.
 */
function unsynchronized(connection: Connection): Connection {
  const subscribeMessage: Subscribe = (callback, message, options) =>
    connection.subscribeMessage(
      message.type !== "camera/webrtc/offer"
        ? callback
        : (event) =>
            callback(
              event.type === "answer"
                ? { ...event, answer: event.answer.replace(/(m=audio.*?a=msid:)\S+/s, "$1sound") }
                : event,
            ),
      message,
      options,
    );
  return new Proxy(connection, {
    get(target, name) {
      if (name === "subscribeMessage") return subscribeMessage;
      const value = Reflect.get(target, name);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

class EboCard extends HTMLElement {
  #config!: Config;
  #hass!: HomeAssistant;
  #video?: Card;
  readonly #root = this.attachShadow({ mode: "open" });
  readonly #pad: HTMLElement;
  readonly #talkButton: HTMLButtonElement;
  readonly #keys = new Set<string>();
  #stopTalking?: () => void;
  #timer?: number;
  #sending = false;
  #turn = 0;
  #forward = 0;

  static getStubConfig(hass: HomeAssistant): Partial<Config> {
    const entity = Object.values(hass.entities).find(
      (e) => e.platform === "ebo_rs" && e.entity_id.startsWith("camera."),
    );
    return { entity: entity?.entity_id };
  }

  constructor() {
    super();
    this.#root.innerHTML = TEMPLATE;
    // Home Assistant's player asks the page for its connection with this event.
    this.#element("video").addEventListener("context-request", (event) => {
      const request = event as ContextRequest;
      const { callback } = request;
      request.callback = (value, unsubscribe) =>
        callback(value?.connection ? { ...value, connection: unsynchronized(value.connection) } : value, unsubscribe);
    });

    this.#pad = this.#element("pad");
    this.#pad.addEventListener("pointerdown", (event) => {
      this.#pad.setPointerCapture(event.pointerId);
      this.#drag(event);
    });
    this.#pad.addEventListener("pointermove", (event) => {
      if (this.#pad.hasPointerCapture(event.pointerId)) this.#drag(event);
    });
    this.#pad.addEventListener("lostpointercapture", () => this.#release());
    this.#pad.addEventListener("keydown", (event) => this.#key(event, true));
    this.#pad.addEventListener("keyup", (event) => this.#key(event, false));
    this.#pad.addEventListener("blur", () => this.#release());

    this.#element("listen").addEventListener("click", () => this.#listen());
    this.#talkButton = this.#element("talk");
    this.#talkButton.addEventListener("click", () => (this.#stopTalking ? this.#stopTalking() : this.#talk()));
    // Browsers only offer the microphone to pages served over HTTPS.
    this.#talkButton.hidden = !navigator.mediaDevices;

    const fullscreen = this.#element("fullscreen");
    fullscreen.addEventListener("click", () =>
      this.matches(":fullscreen") ? document.exitFullscreen() : this.requestFullscreen(),
    );
    fullscreen.hidden = !document.fullscreenEnabled;
    this.addEventListener("fullscreenchange", () => {
      fullscreen.ariaPressed = String(this.matches(":fullscreen"));
    });

    for (const [key, domain, service] of ACTIONS) {
      const button = this.#element<HTMLButtonElement>(key);
      button.addEventListener("click", async () => {
        button.disabled = true;
        try {
          await this.#hass.callService(domain, service, {}, { entity_id: this.#entity(key) });
        } finally {
          button.disabled = false;
        }
      });
    }

    this.#element("swap").addEventListener("click", () => {
      localStorage.setItem(LEFT_HANDED, String(this.toggleAttribute("left-handed")));
    });
  }

  setConfig(config: Partial<Config>) {
    if (!config.entity?.startsWith("camera.")) throw new Error("Set entity to the robot's camera");
    this.#config = { entity: config.entity };
    this.toggleAttribute("left-handed", localStorage.getItem(LEFT_HANDED) === "true");
    this.#showVideo();
  }

  set hass(hass: HomeAssistant) {
    this.#hass = hass;
    const isOn = (key: string) => hass.states[this.#entity(key) ?? ""]?.state === "on";
    this.toggleAttribute("docked", isOn("charging"));
    this.#element("record").ariaPressed = String(isOn("record"));
    if (this.#video) this.#video.hass = hass;
  }

  getCardSize() {
    return 6;
  }

  getGridOptions() {
    return { columns: "full" };
  }

  disconnectedCallback() {
    this.#release();
    this.#stopTalking?.();
  }

  #element<T extends HTMLElement>(id: string): T {
    return this.#root.getElementById(id) as T;
  }

  /** The robot's entity with this translation key. */
  #entity(key: string): string | undefined {
    const { entities } = this.#hass;
    const device = entities[this.#config.entity]?.device_id;
    return Object.values(entities).find((e) => e.device_id === device && e.translation_key === key)?.entity_id;
  }

  async #showVideo() {
    const helpers = await window.loadCardHelpers();
    this.#video = helpers.createCardElement({
      type: "picture-entity",
      entity: this.#config.entity,
      camera_view: "live",
      show_name: false,
      show_state: false,
      tap_action: { action: "none" },
    });
    this.#video.hass = this.#hass;
    this.#element("video").replaceChildren(this.#video);
  }

  #listen() {
    const player = find(this.#root, "ha-camera-stream") as CameraStream | undefined;
    if (!player) return;
    player.muted = !player.muted;
    this.#element("listen").ariaPressed = String(!player.muted);
  }

  async #talk() {
    this.#stopTalking = () => {};
    let microphone: MediaStream | undefined;
    try {
      microphone = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true } });
      const recorder = new MediaRecorder(microphone);
      const { connection } = this.#hass;
      const unsubscribe = await connection.subscribeMessage<{ handler_id: number }>(
        ({ handler_id }) => {
          recorder.ondataavailable = ({ data }) => connection.socket?.send(new Blob([Uint8Array.of(handler_id), data]));
          recorder.start(100);
        },
        { type: "ebo_rs/talk", entity_id: this.#config.entity },
        { resubscribe: false },
      );
      this.#stopTalking = () => {
        this.#endTalk(microphone);
        const end = () => unsubscribe().catch(() => {});
        if (recorder.state === "inactive") {
          end();
        } else {
          recorder.onstop = end;
          recorder.stop();
        }
      };
      this.#talkButton.ariaPressed = "true";
      if (!this.isConnected) this.#stopTalking();
    } catch (error) {
      this.#endTalk(microphone);
      const message = `Cannot talk: ${error instanceof Error ? error.message : error}`;
      this.dispatchEvent(new CustomEvent("hass-notification", { bubbles: true, composed: true, detail: { message } }));
    }
  }

  #endTalk(microphone?: MediaStream) {
    for (const track of microphone?.getTracks() ?? []) track.stop();
    this.#stopTalking = undefined;
    this.#talkButton.ariaPressed = "false";
  }

  #drag(event: PointerEvent) {
    const box = this.#pad.getBoundingClientRect();
    this.#steer(((event.clientX - box.left) / box.width) * 2 - 1, 1 - ((event.clientY - box.top) / box.height) * 2);
  }

  #key(event: KeyboardEvent, down: boolean) {
    if (!(event.key in KEYS)) return;
    event.preventDefault();
    if (down) this.#keys.add(event.key);
    else this.#keys.delete(event.key);
    if (!this.#keys.size) return this.#release();
    let [turn, forward] = [0, 0];
    for (const key of this.#keys) {
      const [x, y] = KEYS[key] ?? [0, 0];
      turn += x;
      forward += y;
    }
    this.#steer(turn, forward);
  }

  #steer(turn: number, forward: number) {
    const length = Math.max(1, Math.hypot(turn, forward));
    this.#turn = turn / length;
    this.#forward = forward / length;
    this.#element("knob").style.translate = `${this.#turn * 75}% ${this.#forward * -75}%`;
    if (!this.#timer) {
      this.#timer = window.setInterval(() => this.#send(), INTERVAL_MS);
      this.#send();
    }
  }

  async #send() {
    if (this.#sending) return;
    const centred = Math.hypot(this.#turn, this.#forward) < DEAD_ZONE;
    this.#sending = true;
    try {
      await this.#move(centred ? 0 : this.#forward, centred ? 0 : this.#turn, MOVE_MS);
    } catch {
      this.#halt();
    } finally {
      this.#sending = false;
    }
  }

  #release() {
    this.#keys.clear();
    if (!this.#timer) return;
    this.#halt();
    this.#move(0, 0, 50).catch(() => {});
  }

  #halt() {
    window.clearInterval(this.#timer);
    this.#timer = undefined;
    this.#element("knob").style.translate = "";
  }

  #move(forward: number, turn: number, duration: number) {
    const data = { forward: Number(forward.toFixed(2)), turn: Number(turn.toFixed(2)), duration };
    return this.#hass.callService("ebo_rs", "move", data, { entity_id: this.#config.entity });
  }
}

customElements.define("ebo-rs-card", EboCard);
window.customCards ??= [];
window.customCards.push({
  type: "ebo-rs-card",
  name: "EBO",
  description: "The robot's live video and a joystick",
});
