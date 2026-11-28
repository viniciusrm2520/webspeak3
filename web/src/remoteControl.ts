// Remote control of a streamer's computer by one viewer.
//
// The viewer asks over the stream's own signaling relay ({cmd:"ctlRequest"}).
// If the streamer accepts, the streamer's page opens a *separate* peer
// connection with one data channel to that viewer - the stream's own
// connection is left alone, since TS6 desktop viewers read its SDP too. The
// viewer's mouse and keyboard travel over that channel; the streamer's page
// hands them to ptt-helper, which turns them into real input (and is where the
// safety rails live: one monitor only, physical Esc ends it, a banner says who
// is in control).
//
// Signaling commands, all relayed by the TS6 server like ICE candidates:
//   viewer   -> streamer  ctlRequest
//   streamer -> viewer    ctlDeny {reason}
//   streamer -> viewer    ctlOffer {sdp}
//   viewer   -> streamer  ctlAnswer {sdp}
//   both                  ctlIce {sdp, mid, mLine}
//   both                  ctlStop {reason}

import { DEFAULT_ICE_SERVERS } from "./stream";

/** One input event, positions as fractions of the shared picture. */
export type ControlInput =
  | { t: "m"; x: number; y: number }
  | { t: "b"; b: number; d: boolean; x: number; y: number }
  | { t: "w"; dx: number; dy: number }
  | { t: "k"; c: string; d: boolean };

const unit = (v: unknown): v is number => typeof v === "number" && v >= 0 && v <= 1;
const finite = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);

/** Checks a message from the data channel; anything malformed is dropped. */
export function parseControlInput(raw: unknown): ControlInput | null {
  let v: Record<string, unknown>;
  try {
    v = JSON.parse(String(raw));
  } catch {
    return null;
  }
  if (!v || typeof v !== "object") return null;
  switch (v.t) {
    case "m":
      return unit(v.x) && unit(v.y) ? { t: "m", x: v.x, y: v.y } : null;
    case "b":
      return (v.b === 0 || v.b === 1 || v.b === 2) && typeof v.d === "boolean" && unit(v.x) && unit(v.y)
        ? { t: "b", b: v.b, d: v.d, x: v.x, y: v.y }
        : null;
    case "w":
      return finite(v.dx) && finite(v.dy) ? { t: "w", dx: v.dx, dy: v.dy } : null;
    case "k":
      return typeof v.c === "string" && /^[A-Za-z0-9]{1,24}$/.test(v.c) && typeof v.d === "boolean"
        ? { t: "k", c: v.c, d: v.d }
        : null;
    default:
      return null;
  }
}

function candidateArgs(c: RTCIceCandidate) {
  return { sdp: c.candidate, mid: c.sdpMid ?? "0", mLine: c.sdpMLineIndex ?? 0 };
}

function candidateFrom(args: unknown): RTCIceCandidateInit | null {
  const a = args as Record<string, unknown> | null;
  if (!a || typeof a.sdp !== "string" || !a.sdp) return null;
  return {
    candidate: a.sdp,
    sdpMid: typeof a.mid === "string" ? a.mid : undefined,
    sdpMLineIndex: typeof a.mLine === "number" ? a.mLine : undefined,
  };
}

const sdpFrom = (args: unknown): string | null => {
  const a = args as Record<string, unknown> | null;
  return a && typeof a.sdp === "string" && a.sdp ? a.sdp : null;
};

/** Holds ICE candidates until the remote description is in place. */
class Peer {
  readonly pc: RTCPeerConnection;
  private ready = false;
  private queued: RTCIceCandidateInit[] = [];

  constructor(iceServers: RTCIceServer[] | undefined, onCandidate: (c: RTCIceCandidate) => void) {
    this.pc = new RTCPeerConnection({ iceServers: iceServers ?? DEFAULT_ICE_SERVERS });
    this.pc.onicecandidate = (ev) => {
      if (ev.candidate) onCandidate(ev.candidate);
    };
  }

  async setRemote(desc: RTCSessionDescriptionInit): Promise<void> {
    await this.pc.setRemoteDescription(desc);
    this.ready = true;
    const queued = this.queued;
    this.queued = [];
    for (const c of queued) await this.pc.addIceCandidate(c).catch(() => {});
  }

  async addCandidate(c: RTCIceCandidateInit): Promise<void> {
    if (!this.ready) this.queued.push(c);
    else await this.pc.addIceCandidate(c).catch(() => {});
  }

  close(): void {
    this.pc.close();
  }
}

export interface ControlHostOptions {
  signal: (clid: number, cmd: string, args: unknown) => void;
  iceServers?: RTCIceServer[];
  /** One checked input event from the controller. */
  onInput: (input: ControlInput) => void;
  /** The data channel is open: input can flow. */
  onOpen: (clid: number) => void;
  /** Control ended, for any reason (including our own close()). */
  onClosed: (clid: number, reason: string) => void;
}

/** The streamer's side: at most one controller at a time. */
export class ControlHost {
  private readonly opts: ControlHostOptions;
  private peer: Peer | null = null;
  controller: number | null = null;

  constructor(opts: ControlHostOptions) {
    this.opts = opts;
  }

  /** Opens the control connection to a viewer the streamer accepted. */
  async open(clid: number): Promise<void> {
    this.close("replaced");
    this.controller = clid;
    const peer = new Peer(this.opts.iceServers, (c) => this.opts.signal(clid, "ctlIce", candidateArgs(c)));
    this.peer = peer;
    const channel = peer.pc.createDataChannel("ctl", { ordered: true });
    channel.onopen = () => {
      if (this.peer === peer) this.opts.onOpen(clid);
    };
    channel.onmessage = (ev) => {
      if (this.peer !== peer) return;
      const input = parseControlInput(ev.data);
      if (input) this.opts.onInput(input);
    };
    channel.onclose = () => {
      if (this.peer === peer) this.close("closed");
    };
    peer.pc.onconnectionstatechange = () => {
      if (this.peer === peer && (peer.pc.connectionState === "failed" || peer.pc.connectionState === "closed")) {
        this.close("failed");
      }
    };
    try {
      const offer = await peer.pc.createOffer();
      await peer.pc.setLocalDescription(offer);
      this.opts.signal(clid, "ctlOffer", { sdp: offer.sdp ?? "" });
    } catch {
      this.close("failed");
    }
  }

  /** Signaling from viewer `clid` (ctlRequest is the caller's to decide). */
  handleSignal(clid: number, cmd: string, args: unknown): void {
    const peer = this.peer;
    if (clid !== this.controller || !peer) return;
    if (cmd === "ctlAnswer") {
      const sdp = sdpFrom(args);
      if (sdp) void peer.setRemote({ type: "answer", sdp }).catch(() => this.close("failed"));
    } else if (cmd === "ctlIce") {
      const c = candidateFrom(args);
      if (c) void peer.addCandidate(c);
    } else if (cmd === "ctlStop") {
      this.close("viewer", false);
    }
  }

  /** Ends control; tells the viewer unless it was the one who ended it. */
  close(reason: string, notify = true): void {
    const clid = this.controller;
    if (clid == null) return;
    this.controller = null;
    const peer = this.peer;
    this.peer = null;
    if (notify) this.opts.signal(clid, "ctlStop", { reason });
    peer?.close();
    this.opts.onClosed(clid, reason);
  }
}

export type ControlGuestState = "off" | "requesting" | "connecting" | "active";

export interface ControlGuestOptions {
  signal: (cmd: string, args: unknown) => void;
  iceServers?: RTCIceServer[];
  /** State changes; `reason` says why it went back to "off". */
  onState: (state: ControlGuestState, reason?: string) => void;
}

/** The viewer's side of one stream. */
export class ControlGuest {
  private readonly opts: ControlGuestOptions;
  private peer: Peer | null = null;
  private channel: RTCDataChannel | null = null;
  state: ControlGuestState = "off";

  constructor(opts: ControlGuestOptions) {
    this.opts = opts;
  }

  request(): void {
    if (this.state !== "off") return;
    this.opts.signal("ctlRequest", {});
    this.setState("requesting");
  }

  handleSignal(cmd: string, args: unknown): void {
    if (cmd === "ctlDeny") {
      const a = args as Record<string, unknown> | null;
      this.end(typeof a?.reason === "string" ? a.reason : "denied", false);
    } else if (cmd === "ctlOffer") {
      const sdp = sdpFrom(args);
      if (sdp && this.state === "requesting") void this.answer(sdp);
    } else if (cmd === "ctlIce") {
      const c = candidateFrom(args);
      if (c && this.peer) void this.peer.addCandidate(c);
    } else if (cmd === "ctlStop") {
      const a = args as Record<string, unknown> | null;
      this.end(typeof a?.reason === "string" ? a.reason : "stopped", false);
    }
  }

  private async answer(sdp: string): Promise<void> {
    const peer = new Peer(this.opts.iceServers, (c) => this.opts.signal("ctlIce", candidateArgs(c)));
    this.peer = peer;
    this.setState("connecting");
    peer.pc.ondatachannel = (ev) => {
      if (this.peer !== peer) return;
      const channel = ev.channel;
      this.channel = channel;
      const opened = () => {
        if (this.peer === peer) this.setState("active");
      };
      if (channel.readyState === "open") opened();
      else channel.onopen = opened;
      channel.onclose = () => {
        if (this.peer === peer) this.end("closed", false);
      };
    };
    peer.pc.onconnectionstatechange = () => {
      if (this.peer === peer && peer.pc.connectionState === "failed") this.end("failed");
    };
    try {
      await peer.setRemote({ type: "offer", sdp });
      const answer = await peer.pc.createAnswer();
      await peer.pc.setLocalDescription(answer);
      this.opts.signal("ctlAnswer", { sdp: answer.sdp ?? "" });
    } catch {
      this.end("failed");
    }
  }

  send(input: ControlInput): void {
    if (this.state === "active" && this.channel?.readyState === "open") this.channel.send(JSON.stringify(input));
  }

  /** Gives control back (or withdraws the request). */
  stop(): void {
    this.end("viewer");
  }

  private end(reason: string, notify = true): void {
    if (this.state === "off") return;
    if (notify) this.opts.signal("ctlStop", { reason });
    this.channel = null;
    this.peer?.close();
    this.peer = null;
    this.setState("off", reason);
  }

  private setState(state: ControlGuestState, reason?: string): void {
    this.state = state;
    this.opts.onState(state, reason);
  }
}
