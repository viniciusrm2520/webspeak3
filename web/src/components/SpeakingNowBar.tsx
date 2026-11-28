import type { ClientInfo, GroupEntry } from "../app/model";
import { useEffect, useRef, useState } from "react";
import { clientAvatarColor, groupBadgeColor } from "../app/shared";
import { useT } from "../i18n";
import { TalkLamp } from "./ChannelTree";
import { AvatarTile, MobileIcon } from "./ui";

/** A pointer someone placed on a stream: position as a fraction of the
 *  picture (0..1, so it lands on the same spot at any size). */
export interface StreamPing {
  id: number;
  streamId: string;
  x: number;
  y: number;
  /** Who pointed; the name is looked up at render time. */
  clientId: number;
}

/** Where the picture sits inside the <video> box (object-fit: contain
 *  letterboxes it), in px relative to the box. */
function contentRect(video: HTMLVideoElement): { left: number; top: number; width: number; height: number } | null {
  const w = video.clientWidth;
  const h = video.clientHeight;
  if (!video.videoWidth || !video.videoHeight || !w || !h) return null;
  const scale = Math.min(w / video.videoWidth, h / video.videoHeight);
  const width = video.videoWidth * scale;
  const height = video.videoHeight * scale;
  return { left: (w - width) / 2, top: (h - height) / 2, width, height };
}

/** Live video inside a card: a stream being watched, or your own preview. */
function TileVideo({
  stream,
  own,
  theater,
  onToggleTheater,
  pings = [],
  nameOf,
  onPing,
}: {
  stream: MediaStream;
  own: boolean;
  /** Widened across the strip (watched streams only). */
  theater?: boolean;
  onToggleTheater?: () => void;
  /** Pointers on this stream, and how to name/color whoever placed them. */
  pings?: StreamPing[];
  nameOf?: (clientId: number) => string;
  /** Viewers only, and only when the gateway can send plugin commands. */
  onPing?: (x: number, y: number) => void;
}) {
  const t = useT();
  const ref = useRef<HTMLVideoElement | null>(null);
  // Starts muted so autoplay is never blocked. Without the native controls
  // the sound toggle is the only way to hear a stream that carries audio.
  const [muted, setMuted] = useState(true);
  // Point mode: clicks place a pointer instead of toggling theater mode.
  const [pointing, setPointing] = useState(false);
  const wrapRef = useRef<HTMLDivElement | null>(null);
  // The picture's box inside the video, so pointers sit on the image and not
  // on the letterbox bars; re-measured whenever the video or card resizes.
  const [picture, setPicture] = useState<ReturnType<typeof contentRect>>(null);
  useEffect(() => {
    if (ref.current && ref.current.srcObject !== stream) ref.current.srcObject = stream;
  }, [stream]);
  useEffect(() => {
    const video = ref.current;
    if (!video) return;
    const measure = () => setPicture(contentRect(video));
    const observer = new ResizeObserver(measure);
    observer.observe(video);
    video.addEventListener("loadedmetadata", measure);
    video.addEventListener("resize", measure);
    measure();
    return () => {
      observer.disconnect();
      video.removeEventListener("loadedmetadata", measure);
      video.removeEventListener("resize", measure);
    };
  }, []);
  useEffect(() => {
    // Your own preview never plays its audio back to you.
    if (ref.current) ref.current.muted = own || muted;
  }, [own, muted]);
  const hasAudio = !own && stream.getAudioTracks().length > 0;
  // The wrapper goes fullscreen (not the bare video) so pointers and the
  // tool buttons stay on top of the picture there too.
  const toggleFullscreen = () => {
    const wrap = wrapRef.current;
    if (!wrap) return;
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
    else void wrap.requestFullscreen?.().catch(() => {});
  };
  const placePing = (e: React.MouseEvent<HTMLVideoElement>) => {
    const video = ref.current;
    const box = video && contentRect(video);
    if (!video || !box || !onPing) return;
    const bounds = video.getBoundingClientRect();
    // getBoundingClientRect is in screen px; clientWidth in layout px (they
    // differ under the interface-scale zoom).
    const zoom = bounds.width / video.clientWidth || 1;
    const x = ((e.clientX - bounds.left) / zoom - box.left) / box.width;
    const y = ((e.clientY - bounds.top) / zoom - box.top) / box.height;
    if (x < 0 || x > 1 || y < 0 || y > 1) return;
    onPing(x, y);
  };
  const soundLabel = muted ? t("toolbar.unmuteSound") : t("toolbar.muteSound");
  return (
    <div ref={wrapRef} className={`ts-speaking-now-video-wrap${pointing ? " ts-speaking-now-pointing" : ""}`}>
      <video
        ref={ref}
        className="ts-speaking-now-video"
        autoPlay
        playsInline
        muted
        title={own ? undefined : pointing ? t("stream.pointHint") : theater ? t("stream.theaterOff") : t("stream.theaterOn")}
        onClick={
          own || (!onToggleTheater && !pointing)
            ? undefined
            : (e) => {
                // Not a member selection: the click is about the video.
                e.stopPropagation();
                if (pointing) placePing(e);
                else if (!document.fullscreenElement) onToggleTheater?.();
              }
        }
      />
      {picture && pings.length > 0 && (
        <div
          className="ts-stream-pings"
          style={{ left: picture.left, top: picture.top, width: picture.width, height: picture.height }}
          aria-live="polite"
        >
          {pings.map((p) => {
            const name = nameOf?.(p.clientId) ?? "";
            return (
              <span
                key={p.id}
                className="ts-stream-ping"
                style={{ left: `${p.x * 100}%`, top: `${p.y * 100}%`, "--ping-color": clientAvatarColor(name) } as React.CSSProperties}
              >
                <span className="ts-stream-ping-dot" aria-hidden="true" />
                <span className="ts-stream-ping-name">{name}</span>
              </span>
            );
          })}
        </div>
      )}
      {!own && (
        <div className="ts-speaking-now-video-tools">
          {onPing && (
            <button
              className={pointing ? "ts-speaking-now-tool-on" : undefined}
              title={pointing ? t("stream.pointHint") : t("stream.point")}
              aria-label={t("stream.point")}
              aria-pressed={pointing}
              onClick={(e) => {
                e.stopPropagation();
                setPointing((v) => !v);
              }}
            >
              <MobileIcon name="pointer" />
            </button>
          )}
          {hasAudio && (
            <button
              title={soundLabel}
              aria-label={soundLabel}
              onClick={(e) => {
                e.stopPropagation();
                setMuted((m) => !m);
              }}
            >
              <MobileIcon name={muted ? "soundOff" : "sound"} />
            </button>
          )}
          <button
            title={t("stream.expand")}
            aria-label={t("stream.expand")}
            onClick={(e) => {
              e.stopPropagation();
              toggleFullscreen();
            }}
          >
            <MobileIcon name="expand" />
          </button>
        </div>
      )}
    </div>
  );
}

/** Standard layout: streams on the member cards. */
export interface TileStreams {
  /** Whether the stream of this client can be joined (its id is known). */
  canWatch: (clientId: number) => boolean;
  watchingClientId: number | null;
  /** Media of the stream being watched, once it arrived. */
  media: MediaStream | null;
  /** You are broadcasting, and the capture to preview. */
  selfLive: boolean;
  selfPreview: MediaStream | null;
  /** People watching your broadcast, shown as your card's status. */
  selfViewers: number;
  /** Pointers on the stream you watch, and on your own broadcast. */
  watchPings: StreamPing[];
  selfPings: StreamPing[];
  /** Sends a pointer on the watched stream; absent when unsupported. */
  onPing?: (x: number, y: number) => void;
  onWatch: (clientId: number) => void;
  onStopWatching: () => void;
}

/** Pulse-theme-only: a row of avatar tiles for everyone in the player's current
 *  channel, with a highlighted ring on whoever is currently talking - the
 *  "who's speaking" strip from the reference client's connected view. Purely
 *  derived from state ChannelTree already has (own channel + `talkers`), no
 *  new backend data needed. */
export function SpeakingNowBar({
  clients,
  talkers,
  ownClientId,
  images,
  serverGroups,
  selectedClientId,
  showStatus,
  streams,
  onSelect,
  onOpenPrivateChat,
  onContextMenu,
}: {
  clients: ClientInfo[];
  talkers: Set<number>;
  ownClientId: number | null;
  images: Record<string, string>;
  /** IDE layout only: render group tags and a mic status next to the name. */
  serverGroups?: GroupEntry[] | null;
  selectedClientId: number | null;
  /** Standard layout: a status line (talking, away, muted) under the name. */
  showStatus?: boolean;
  /** Standard layout: LIVE badge, a Watch button and the video in the card. */
  streams?: TileStreams;
  onSelect: (clientId: number) => void;
  onOpenPrivateChat: (clientId: number, clientName: string) => void;
  onContextMenu: (e: React.MouseEvent, clientId: number, clientName: string, isSelf: boolean) => void;
}) {
  const t = useT();
  // Which watched stream is widened (theater mode); dropped when it stops.
  const [theaterId, setTheaterId] = useState<number | null>(null);
  const own = clients.find((c) => c.id === ownClientId);
  if (!own) return null;
  const channelClients = clients.filter((c) => c.channel === own.channel);
  if (channelClients.length === 0) return null;

  return (
    <div className="ts-speaking-now">
      {channelClients.map((c) => {
        const isSelf = c.id === ownClientId;
        const live = !!streams && (isSelf ? streams.selfLive : !!c.isStreaming);
        const video =
          streams && isSelf && streams.selfLive
            ? streams.selfPreview
            : streams && streams.watchingClientId === c.id
              ? streams.media
              : null;
        const watching = !!streams && !isSelf && streams.watchingClientId === c.id;
        const theater = watching && !!video && theaterId === c.id;
        return (
        <div
          key={c.id}
          className={`ts-speaking-now-tile${talkers.has(c.id) ? " ts-speaking-now-tile-active" : ""}${
            c.id === selectedClientId ? " ts-speaking-now-tile-selected" : ""
          }${live ? " ts-speaking-now-tile-live" : ""}${video || watching ? " ts-speaking-now-tile-video" : ""}${theater ? " ts-speaking-now-tile-theater" : ""}`}
          title={c.name}
          onClick={() => onSelect(c.id)}
          onDoubleClick={c.id === ownClientId ? undefined : () => onOpenPrivateChat(c.id, c.name)}
          onContextMenu={(e) => onContextMenu(e, c.id, c.name, c.id === ownClientId)}
        >
          {video ? (
            <TileVideo
              stream={video}
              own={isSelf}
              theater={theater}
              onToggleTheater={watching ? () => setTheaterId(theater ? null : c.id) : undefined}
              pings={isSelf ? streams?.selfPings : streams?.watchPings}
              nameOf={(id) => clients.find((x) => x.id === id)?.name ?? "?"}
              onPing={watching ? streams?.onPing : undefined}
            />
          ) : watching ? (
            <span className="ts-speaking-now-video ts-speaking-now-video-wait">{t("stream.state.connecting")}</span>
          ) : (
            <AvatarTile client={c} images={images} className="ts-speaking-now-avatar" isSelf={isSelf} />
          )}
          {live && <span className="ts-speaking-now-live">{t("stream.live")}</span>}
          {watching && (
            <button
              className="ts-speaking-now-stop"
              title={t("stream.stop")}
              aria-label={t("stream.stop")}
              onClick={(e) => {
                e.stopPropagation();
                setTheaterId(null);
                streams.onStopWatching();
              }}
            >
              ✕
            </button>
          )}
          {serverGroups === undefined ? (
            <>
              <span className="ts-speaking-now-name">{c.name}</span>
              {showStatus && (
                <span className="ts-speaking-now-state">
                  {live && isSelf
                    ? t("publish.viewers", { count: String(streams.selfViewers) })
                    : live
                    ? t("tree.streaming")
                    : talkers.has(c.id)
                    ? t("tree.talking")
                    : c.away
                      ? t("tree.away")
                      : c.outputMuted
                        ? t("tree.soundMuted")
                        : c.inputMuted || !c.inputHardwareEnabled
                          ? t("tree.micMuted")
                          : " "}
                </span>
              )}
              {live && !isSelf && !watching && streams.canWatch(c.id) && (
                <button
                  className="ts-speaking-now-watch"
                  onClick={(e) => {
                    e.stopPropagation();
                    streams.onWatch(c.id);
                  }}
                >
                  ▶ {t("clientContext.watchStream")}
                </button>
              )}
            </>
          ) : (
            <div className="ts-speaking-now-body">
              <div className="ts-speaking-now-head">
                <span className="ts-speaking-now-name">{c.name}</span>
                {talkers.has(c.id) ? (
                  <span className="ts-speaking-now-bars" aria-hidden="true">
                    <i />
                    <i />
                    <i />
                  </span>
                ) : (
                  (c.inputMuted || !c.inputHardwareEnabled) && (
                    <TalkLamp talking={false} inputMuted={c.inputMuted} inputHardwareEnabled={c.inputHardwareEnabled} />
                  )
                )}
              </div>
              <div className="ts-speaking-now-groups">
                {c.serverGroups
                  .map((gid) => serverGroups?.find((g) => g.id === gid))
                  .filter((g): g is GroupEntry => !!g)
                  .map((g) => (
                    <span
                      key={g.id}
                      className="ts-speaking-now-group"
                      style={{ "--group-color": g.iconId ? groupBadgeColor(g.iconId) : "#71717a" } as React.CSSProperties}
                    >
                      {g.name}
                    </span>
                  ))}
              </div>
              {(c.away || c.outputMuted) && (
                <div className="ts-speaking-now-status">
                  {c.away ? `${t("tree.away")}${c.awayMessage ? `: ${c.awayMessage}` : ""}` : t("tree.soundMuted")}
                </div>
              )}
            </div>
          )}
        </div>
        );
      })}
    </div>
  );
}
