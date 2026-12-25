// Live video of the robot with a joystick and buttons over it.

// A movement outlasts the interval, so driving is smooth, and the robot stops
// by itself soon after the browser goes silent.
const INTERVAL_MS = 50;
const MOVE_MS = 400;
const DEAD_ZONE = 0.12;
const LEFT_HANDED = "ebo-rs-left-handed";
const KEYS = { ArrowUp: [0, 1], ArrowDown: [0, -1], ArrowLeft: [-1, 0], ArrowRight: [1, 0] };

/** The first element with this name, inside shadow roots too. */
function find(root, name) {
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
function unsynchronized(connection) {
  const subscribeMessage = (callback, message, options) =>
    connection.subscribeMessage(
      message.type !== "camera/webrtc/offer"
        ? callback
        : (event) =>
            callback(
              event.type === "answer"
                ? { ...event, answer: event.answer.replace(/(m=audio[^]*?a=msid:)\S+/, "$1sound") }
                : event,
            ),
      message,
      options,
    );
  return new Proxy(connection, {
    get(target, name) {
      if (name === "subscribeMessage") return subscribeMessage;
      const value = target[name];
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
}

class EboCard extends HTMLElement {
  static getStubConfig(hass) {
    const entity = Object.values(hass.entities).find((e) => e.platform === "ebo_rs" && e.entity_id.startsWith("camera."));
    return { entity: entity?.entity_id };
  }

  setConfig(config) {
    if (!config.entity?.startsWith("camera.")) throw new Error("Set entity to the robot's camera");
    this._config = config;
    this._build();
  }

  set hass(hass) {
    this._hass = hass;
    const isOn = (key) => hass.states[this._entity(key)]?.state === "on";
    this.toggleAttribute("docked", isOn("charging"));
    this.shadowRoot.getElementById("record").ariaPressed = String(isOn("record"));
    if (this._video) this._video.hass = hass;
  }

  /** The robot's entity with this translation key. */
  _entity(key) {
    const { entities } = this._hass;
    const device = entities[this._config.entity]?.device_id;
    return Object.values(entities).find((e) => e.device_id === device && e.translation_key === key)?.entity_id;
  }

  getCardSize() {
    return 6;
  }

  getGridOptions() {
    return { columns: "full" };
  }

  disconnectedCallback() {
    this._release();
    this._stopTalking?.();
  }

  async _build() {
    const root = this.shadowRoot || this.attachShadow({ mode: "open" });
    root.innerHTML = `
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
    // Home Assistant's player asks the page for its connection with this event.
    root.getElementById("video").addEventListener("context-request", (event) => {
      const { callback } = event;
      event.callback = (value, unsubscribe) =>
        callback(value?.connection ? { ...value, connection: unsynchronized(value.connection) } : value, unsubscribe);
    });
    this._pad = root.getElementById("pad");
    this._knob = root.getElementById("knob");
    this._pad.addEventListener("pointerdown", (event) => {
      this._pad.setPointerCapture(event.pointerId);
      this._drag(event);
    });
    this._pad.addEventListener("pointermove", (event) => {
      if (this._pad.hasPointerCapture(event.pointerId)) this._drag(event);
    });
    this._pad.addEventListener("lostpointercapture", () => this._release());
    this._keys = new Set();
    this._pad.addEventListener("keydown", (event) => this._key(event, true));
    this._pad.addEventListener("keyup", (event) => this._key(event, false));
    this._pad.addEventListener("blur", () => this._release());

    this._listenButton = root.getElementById("listen");
    this._listenButton.addEventListener("click", () => this._listen());
    this._talkButton = root.getElementById("talk");
    this._talkButton.addEventListener("click", () => (this._stopTalking ? this._stopTalking() : this._talk()));
    // Browsers only offer the microphone to pages served over HTTPS.
    this._talkButton.hidden = !navigator.mediaDevices;
    this._fullscreenButton = root.getElementById("fullscreen");
    this._fullscreenButton.addEventListener("click", () =>
      this.matches(":fullscreen") ? document.exitFullscreen() : this.requestFullscreen(),
    );
    this._fullscreenButton.hidden = !document.fullscreenEnabled;
    this.onfullscreenchange = () => {
      this._fullscreenButton.ariaPressed = String(this.matches(":fullscreen"));
    };

    for (const [key, domain, service] of [
      ["dock", "button", "press"],
      ["undock", "button", "press"],
      ["photo", "button", "press"],
      ["record", "switch", "toggle"],
    ]) {
      const button = root.getElementById(key);
      button.addEventListener("click", async () => {
        button.disabled = true;
        try {
          await this._hass.callService(domain, service, {}, { entity_id: this._entity(key) });
        } finally {
          button.disabled = false;
        }
      });
    }

    this.toggleAttribute("left-handed", localStorage.getItem(LEFT_HANDED) === "true");
    root.getElementById("swap").addEventListener("click", () => {
      localStorage.setItem(LEFT_HANDED, this.toggleAttribute("left-handed"));
    });

    const helpers = await window.loadCardHelpers();
    this._video = helpers.createCardElement({
      type: "picture-entity",
      entity: this._config.entity,
      camera_view: "live",
      show_name: false,
      show_state: false,
      tap_action: { action: "none" },
    });
    this._video.hass = this._hass;
    root.getElementById("video").append(this._video);
  }

  _listen() {
    const player = find(this.shadowRoot, "ha-camera-stream");
    if (!player) return;
    player.muted = !player.muted;
    this._listenButton.ariaPressed = String(!player.muted);
  }

  async _talk() {
    this._stopTalking = () => {};
    let microphone;
    try {
      microphone = await navigator.mediaDevices.getUserMedia({ audio: { echoCancellation: true } });
      const recorder = new MediaRecorder(microphone);
      const { connection } = this._hass;
      const unsubscribe = await connection.subscribeMessage(
        ({ handler_id }) => {
          recorder.ondataavailable = ({ data }) => connection.socket.send(new Blob([Uint8Array.of(handler_id), data]));
          recorder.start(100);
        },
        { type: "ebo_rs/talk", entity_id: this._config.entity },
        { resubscribe: false },
      );
      this._stopTalking = () => {
        this._endTalk(microphone);
        recorder.onstop = () => unsubscribe().catch(() => {});
        if (recorder.state === "inactive") recorder.onstop();
        else recorder.stop();
      };
      this._talkButton.ariaPressed = "true";
      if (!this.isConnected) this._stopTalking();
    } catch (error) {
      this._endTalk(microphone);
      this.dispatchEvent(new CustomEvent("hass-notification", { bubbles: true, composed: true, detail: { message: `Cannot talk: ${error.message}` } }));
    }
  }

  _endTalk(microphone) {
    microphone?.getTracks().forEach((track) => track.stop());
    this._stopTalking = undefined;
    this._talkButton.ariaPressed = "false";
  }

  _drag(event) {
    const box = this._pad.getBoundingClientRect();
    this._steer(
      ((event.clientX - box.left) / box.width) * 2 - 1,
      1 - ((event.clientY - box.top) / box.height) * 2,
    );
  }

  _key(event, down) {
    if (!(event.key in KEYS)) return;
    event.preventDefault();
    if (down) this._keys.add(event.key);
    else this._keys.delete(event.key);
    if (!this._keys.size) return this._release();
    const held = [...this._keys].map((key) => KEYS[key]);
    this._steer(held.reduce((sum, [x]) => sum + x, 0), held.reduce((sum, [, y]) => sum + y, 0));
  }

  _steer(turn, forward) {
    const length = Math.max(1, Math.hypot(turn, forward));
    this._turn = turn / length;
    this._forward = forward / length;
    this._knob.style.translate = `${this._turn * 75}% ${this._forward * -75}%`;
    if (!this._timer) {
      this._timer = setInterval(() => this._send(), INTERVAL_MS);
      this._send();
    }
  }

  async _send() {
    if (this._sending) return;
    const centred = Math.hypot(this._turn, this._forward) < DEAD_ZONE;
    this._sending = true;
    try {
      await this._move(centred ? 0 : this._forward, centred ? 0 : this._turn, MOVE_MS);
    } catch {
      this._halt();
    } finally {
      this._sending = false;
    }
  }

  _release() {
    this._keys?.clear();
    if (!this._timer) return;
    this._halt();
    this._move(0, 0, 50).catch(() => {});
  }

  _halt() {
    clearInterval(this._timer);
    this._timer = undefined;
    this._knob.style.translate = "";
  }

  _move(forward, turn, duration) {
    const data = { forward: Number(forward.toFixed(2)), turn: Number(turn.toFixed(2)), duration };
    return this._hass.callService("ebo_rs", "move", data, { entity_id: this._config.entity });
  }
}

customElements.define("ebo-rs-card", EboCard);
window.customCards = window.customCards || [];
window.customCards.push({ type: "ebo-rs-card", name: "EBO", description: "The robot's live video and a joystick" });
