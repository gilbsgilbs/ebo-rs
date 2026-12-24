// Live video of the robot with a joystick over it.

// A movement outlasts the interval, so driving is smooth, and the robot stops
// by itself soon after the browser goes silent.
const INTERVAL_MS = 150;
const MOVE_MS = 400;
const DEAD_ZONE = 0.12;
const KEYS = { ArrowUp: [0, 1], ArrowDown: [0, -1], ArrowLeft: [-1, 0], ArrowRight: [1, 0] };

class EboCard extends HTMLElement {
  static getStubConfig(hass) {
    const entity = Object.values(hass.entities).find((e) => e.platform === "ebo" && e.entity_id.startsWith("camera."));
    return { entity: entity?.entity_id };
  }

  setConfig(config) {
    if (!config.entity?.startsWith("camera.")) throw new Error("Set entity to the robot's camera");
    this._config = config;
    this._build();
  }

  set hass(hass) {
    this._hass = hass;
    if (this._video) this._video.hass = hass;
  }

  getCardSize() {
    return 6;
  }

  getGridOptions() {
    return { columns: "full" };
  }

  disconnectedCallback() {
    this._release();
  }

  async _build() {
    const root = this.shadowRoot || this.attachShadow({ mode: "open" });
    root.innerHTML = `
      <style>
        :host { display: block; position: relative; }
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
      </style>
      <div id="video"></div>
      <div id="pad" tabindex="0" role="application" aria-label="Drive the robot with the arrow keys"><div id="knob"></div></div>`;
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
    return this._hass.callService("ebo", "move", data, { entity_id: this._config.entity });
  }
}

customElements.define("ebo-card", EboCard);
window.customCards = window.customCards || [];
window.customCards.push({ type: "ebo-card", name: "EBO", description: "The robot's live video and a joystick" });
