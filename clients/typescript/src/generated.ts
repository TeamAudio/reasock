// Generated from openrpc.json by scripts/generate.mjs. Don't edit by hand:
// run `npm run generate` after the protocol changes.

/** The protocol version these types describe. */
export const PROTOCOL_VERSION = "0.6.0";

export interface ActionCapabilities {
  register: boolean;
  run: boolean;
}

/** Selected items when an action runs, capped like selection notifications. */
export interface ActionContext {
  /** Up to the first 256 selected items. */
  selectedItems: Item[];
  selectedItemCount: number;
  /**
   * More items are selected than `selectedItems` holds; use
   * `items.listSelected` for the rest.
   */
  truncated: boolean;
}

/** Params of `action.triggered`. */
export interface ActionTriggered {
  /** The id the action was registered with. */
  id: string;
  /** The action's named command, `_REASOCK_<client>_<id>`. */
  command: string;
  context: ActionContext;
}

export type Arrange = "sequence" | "tracks" | "takes";

export interface AuditionFxCapabilities {
  /** Version of the audition contract. */
  version: number;
  /** `items.insert` accepts `copyAuditionFx`. */
  copyToTake: boolean;
}

/** Result of `audition.open`. */
export interface AuditionOpened {
  /** Opaque handle for this lease. */
  session: string;
  /** Always 0: the first `audition.play` must use a higher generation. */
  generation: number;
  /** The audition chain's revision, for `items.insert`'s `copyAuditionFx`. */
  revision: string;
  /**
   * Whether the track has anticipative FX processing turned off (its
   * "Prevent anticipative FX" performance option). With it on, REAPER
   * renders the track's FX ahead of time, so the audition responds to
   * play, seek and stop roughly as late as REAPER's render-ahead buffer
   * (around 200 ms by default); a client may suggest turning it off. Read
   * only: opening never changes it.
   */
  preventsAnticipativeFx: boolean;
}

/** Result of `audition.play` and `audition.seek`. */
export interface AuditionPosition {
  generation: number;
  /** Seconds into the file, rounded to its nearest sample frame. */
  positionSec: number;
}

/** Params of `audition.positionChanged`. */
export interface AuditionPositionChanged {
  session: string;
  generation: number;
  /** Seconds into the file. */
  positionSec: number;
}

export type AuditionReason = "play" | "seek" | "stop" | "ended" | "revisionChanged" | "previewFailed" | "closed" | "projectChanged" | "trackDeleted" | "recording" | "shutdown";

export type AuditionState = "playing" | "stopped" | "invalidated";

/** Params of `audition.stateChanged`. */
export interface AuditionStateChanged {
  session: string;
  generation: number;
  revision: string;
  state: AuditionState;
  /** Seconds into the file; 0 when nothing has played. */
  positionSec: number;
  reason: AuditionReason;
}

/** Result of `audition.stop`. */
export interface AuditionStopped {
  generation: number;
}

export interface Capabilities {
  actions: ActionCapabilities;
  events: EventCapabilities;
  /**
   * Every method this server supports. Added in protocol 0.4.0: when it's
   * missing, the server supports only the methods of protocol 0.3.0.
   */
  methods: string[];
  /**
   * The FX-audition feature (`audition.*` and `items.insert`'s
   * `copyAuditionFx`). Added in protocol 0.6.0.
   */
  auditionFx: AuditionFxCapabilities;
}

export interface ClientInfo {
  /** Namespaces everything this connection registers. */
  name: string;
  version?: string | null;
}

/**
 * Options for collection events (`items.selectionChanged`,
 * `tracks.selectionChanged`). Notifications never carry more than `limit`
 * GUIDs or entries; anything left out is flagged with `truncated`.
 */
export interface CollectionOptions {
  /** Which full entries to send. Defaults to `changed`. */
  include?: Include;
  /** The most GUIDs or entries one notification may carry. Defaults to 256. */
  limit?: number | null;
}

/** A command ID, such as 40182, or a named command, such as `_SWS_ABOUT`. */
export type CommandRef = number | string;

export interface CopyAuditionFx {
  /** From `audition.open`. */
  session: string;
  /**
   * The audition chain's revision, from `audition.open` or
   * `audition.stateChanged`.
   */
  revision: string;
}

/** How much of REAPER's main thread Tell is using. Times are in microseconds. */
export interface DebugStats {
  /** Length of the measurement window. */
  seconds: number;
  /** Per timer tick: snapshots, comparisons, and serializing notifications. */
  ticks: Timing;
  events: {
    "items.selectionChanged"?: EventTiming;
    "project.changed"?: EventTiming;
    "project.edited"?: EventTiming;
    "tracks.selectionChanged"?: EventTiming;
    "transport.changed"?: EventTiming;
  };
  /**
   * Per method: calls, and their time on the main thread (not counting
   * serializing the reply).
   */
  methods: { [key: string]: Timing };
  /**
   * Longest whole timer tick (calls, audition upkeep, and events), in
   * milliseconds.
   */
  timerTickMaxMs: number;
  /** Audition previews registered with REAPER right now (0 or 1). */
  auditionActivePreviews: number;
  /** Media sources the audition created since REAPER started. */
  auditionSourcesCreated: number;
  /** Media sources the audition destroyed since REAPER started. */
  auditionSourcesDestroyed: number;
  /** Audition calls answered `superseded` since REAPER started. */
  auditionSuperseded: number;
  /**
   * Previews whose track was deleted while they played. REAPER removes
   * such a preview itself; its register is leaked rather than freed, so
   * each one also shows as a source created but not destroyed.
   */
  auditionDetachedOnTrackDelete: number;
}

/** A result with nothing to report. */
export type Empty = { [key: string]: unknown };

export interface EventCapabilities {
  available: EventName[];
}

/** An event a client can subscribe to; also its notification method name. */
export type EventName = "transport.changed" | "project.changed" | "project.edited" | "items.selectionChanged" | "tracks.selectionChanged";

export interface EventTiming {
  /** The cheap change check, every tick. */
  check: Timing;
  /** Full snapshots, only when the check shows a change. */
  snapshot: Timing;
  compare: Timing;
  /** Notifications queued, counting each recipient. */
  sent: number;
  /** Size of the most recent notification. */
  lastBytes: number;
}

/**
 * An extension data key: up to 128 ASCII letters, digits, and `_ . : -`.
 * Start keys with your app's name, such as `myapp.id`, so they don't clash
 * with other programs'. REAPER saves the data in the project.
 */
export type ExtKey = string;

/** Which full entries a collection notification carries. */
export type Include = "none" | "changed" | "all";

export interface InitializeResult {
  protocolVersion: string;
  server: ServerInfo;
  reaper: ReaperInfo;
  /** This connection's number, unique while REAPER runs. */
  connection: number;
  capabilities: Capabilities;
}

/** A media file to insert, or part of one. */
export interface InsertFile {
  /** Absolute path of an audio, video, or MIDI file. */
  path: string;
  /**
   * Seconds into the file where the item starts playing. Defaults to 0.
   * Not supported for MIDI files.
   */
  sourceStart?: number | null;
  /**
   * Seconds of the file to use, more than 0. Defaults to the rest of the
   * file after `sourceStart`. A range up to 1 ms past the end of the file
   * is shortened to fit. Not supported for MIDI files.
   */
  length?: number | null;
  /** The take's name. Defaults to the file's name. */
  name?: string | null;
  /**
   * The new item's notes. With `arrange: takes`, only the first file may
   * have notes or ext, since there's one new item.
   */
  notes?: string | null;
  /**
   * Extension data for the new item (at most 64 KiB per value), saved as
   * part of the insert's undo point.
   */
  ext?: { [key: string]: string } | null;
}

export type InsertPosition = PositionKeyword | number;

/** Result of `items.insert`. */
export interface Inserted {
  /** The new items, in the order of `files`. */
  items: Item[];
  /** FX copied onto the new take; only when `copyAuditionFx` was given. */
  copiedFxCount?: number | null;
}

/** A media item. `guid` is stable across sessions. */
export interface Item {
  guid: string;
  /** Name of the active take. */
  name: string | null;
  /** Source file of the active take, or null for MIDI and empty items. */
  path: string | null;
  /** Name of the item's track; empty when the track has no name. */
  track: string | null;
  trackGuid: string | null;
  /** Seconds from the project start. */
  position: number;
  /** Seconds. */
  length: number;
  /** How many takes the item has; see `takes.list`. */
  takeCount: number;
  /** GUID of the active take, or null for an empty item. */
  takeGuid: string | null;
  /** Seconds into the active take's source where the item starts playing. */
  startOffset: number | null;
  /** The active take's playback rate; 1.0 is normal speed. */
  playRate: number | null;
  /**
   * Whether the item repeats its source when it's longer than the source.
   * When it does, `startOffset + length * playRate` can run past the end
   * of the file.
   */
  loopSource: boolean;
  /** The item's notes. Only present when asked for with `notes`. */
  notes?: string | null;
  /**
   * Extension data for the keys asked for with `ext`; null where a key
   * isn't set. Only present when asked for.
   */
  ext?: { [key: string]: string | null } | null;
}

/** Changes to one item. Fields left out are left alone. */
export interface ItemChanges {
  guid: string;
  /** Replaces the item's notes. */
  notes?: string | null;
  /** Sets each key to its value (at most 64 KiB), or removes it when null. */
  ext?: { [key: string]: string | null } | null;
}

/** Params of `items.selectionChanged`. */
export interface ItemsChange {
  /** How many are selected. */
  count: number;
  /**
   * GUIDs newly selected. Omitted, like `removed` and `changed`,
   * when the change is larger than the subscription's `limit`.
   */
  added?: string[] | null;
  /** GUIDs no longer selected. */
  removed?: string[] | null;
  /** GUIDs still selected whose details changed. */
  changed?: string[] | null;
  /**
   * Full entries, per the subscription's `include` option, in
   * selection order.
   */
  items?: Item[] | null;
  /**
   * Something this subscription asks for was left out because it
   * exceeded `limit`. Page through the selection to catch up.
   */
  truncated: boolean;
}

/**
 * Result of `items.get`: each entry in the same position as its GUID, or
 * null if there is no such item.
 */
export interface ItemsFound {
  items: (Item | null)[];
}

/** Result of `items.listSelected` and `items.list`. */
export interface ItemsPage {
  /** Total selected items. */
  count: number;
  offset: number;
  items: Item[];
}

/** A marker or region. */
export interface Marker {
  /**
   * Stable across sessions once the project is saved (REAPER 7 assigns
   * GUIDs to markers and regions when a project is loaded).
   */
  guid: string | null;
  /** The number shown in REAPER. Markers and regions are numbered separately. */
  number: number;
  name: string;
  region: boolean;
  /** Seconds from the project start. */
  position: number;
  /** Where a region ends, in seconds; null for markers. */
  end: number | null;
}

/** Result of `markers.list`. */
export interface MarkersPage {
  /** Total markers and regions. */
  count: number;
  offset: number;
  /** In position order. */
  markers: Marker[];
}

export type PositionKeyword = "cursor" | "play";

/** Params of `project.changed`. */
export interface Project {
  /**
   * Opaque id of the current project, issued by this server. It changes
   * whenever a different project becomes current (a tab switch, a close, a
   * reload), even for unsaved projects. Pass it to `audition.open`.
   */
  id: string;
  /** Index of the project's tab. */
  tab: number | null;
  /** File name without extension, or null until the project is saved. */
  name: string | null;
  /** Path of the project file, or null until the project is saved. */
  path: string | null;
  /** Whether there are unsaved changes. */
  dirty: boolean;
}

/** Params of `project.edited`. */
export interface ProjectEdit {
  /** Increases with every change to the project. */
  stateChangeCount: number;
  /** Description of the most recent undo point, for example "Move media items". */
  lastUndo: string | null;
}

export interface RanAction {
  commandId: number;
}

export interface ReaperInfo {
  /** For example "7.78/macOS-arm64". */
  version: string;
}

export interface RegisteredAction {
  /** Named command, stable across sessions: `_REASOCK_<client>_<id>`. */
  command: string;
  /** Numeric ID for this REAPER session only. */
  commandId: number;
}

export interface ServerInfo {
  name: string;
  version: string;
}

/** An event name, or an event with options. */
export type Subscription = EventName | {
  event: EventName;
  options?: CollectionOptions | null;
};

export interface Subscriptions {
  /** All of this connection's subscriptions. */
  events: EventName[];
}

/** A take of a media item. `guid` is stable across sessions. */
export interface Take {
  guid: string;
  name: string | null;
  /** Source file, or null for MIDI and empty takes. */
  path: string | null;
  /** Whether this is the item's active take. */
  active: boolean;
  /** Seconds into the source where the take starts playing. */
  startOffset: number;
  /** 1.0 is normal speed. */
  playRate: number;
  /**
   * Extension data for the keys asked for with `ext`; null where a key
   * isn't set. Only present when asked for.
   */
  ext?: { [key: string]: string | null } | null;
}

/** Changes to one take. Fields left out are left alone. */
export interface TakeChanges {
  guid: string;
  /** Renames the take. */
  name?: string | null;
  /**
   * Points the take at another file, such as a moved or renamed copy,
   * keeping its offset, rate, and length. Absolute, and checked like
   * `items.insert`'s files: errors say which entry in `data`.
   */
  path?: string | null;
  /** Sets each key to its value (at most 64 KiB), or removes it when null. */
  ext?: { [key: string]: string | null } | null;
}

/** Result of `takes.list`. */
export interface Takes {
  /** GUID of the item. */
  item: string;
  /** In REAPER's order. */
  takes: Take[];
}

/** A span of the timeline, in seconds from the project start. */
export interface TimeRange {
  start: number;
  end: number;
}

export interface Timing {
  count: number;
  avgUs: number;
  maxUs: number;
}

/** A track. `guid` is stable across sessions. */
export interface Track {
  guid: string;
  /** Empty when the track has no name. */
  name: string | null;
  /** 1-based position, as shown in REAPER. */
  number: number;
}

export type TrackKeyword = "current" | "selected" | "new";

export type TrackTarget = TrackKeyword | string;

/** Params of `tracks.selectionChanged`. */
export interface TracksChange {
  /** How many are selected. */
  count: number;
  /**
   * GUIDs newly selected. Omitted, like `removed` and `changed`,
   * when the change is larger than the subscription's `limit`.
   */
  added?: string[] | null;
  /** GUIDs no longer selected. */
  removed?: string[] | null;
  /** GUIDs still selected whose details changed. */
  changed?: string[] | null;
  /**
   * Full entries, per the subscription's `include` option, in
   * selection order.
   */
  tracks?: Track[] | null;
  /**
   * Something this subscription asks for was left out because it
   * exceeded `limit`. Page through the selection to catch up.
   */
  truncated: boolean;
}

/** Result of `tracks.get`. */
export interface TracksFound {
  tracks: (Track | null)[];
}

/** Result of `tracks.listSelected` and `tracks.list`. */
export interface TracksPage {
  /** Total selected tracks. */
  count: number;
  offset: number;
  tracks: Track[];
}

/** Params of `transport.changed`. */
export interface Transport {
  playing: boolean;
  paused: boolean;
  recording: boolean;
  /** Seconds from the project start. */
  editCursor: number;
  /** Null when nothing is selected. */
  timeSelection: TimeRange | null;
}

/** Every method, with its params and result. */
export interface Methods {
  /**
   * Start a session
   * 
   * Must be the first call on a connection. WebSocket clients prove they run as the same user as REAPER by sending the `token` from its instance file. The server always answers with its own `protocolVersion`; if that differs from the client's, the client decides whether to continue.
   */
  "initialize": {
    params: {
      protocolVersion: string;
      client: ClientInfo;
      /**
       * Required on WebSocket connections: the `token` from this REAPER's
       * instance file (`~/.reasock/instances/<pid>.json`), which only the
       * current user can read.
       */
      token?: string | null;
      /** Reserved for features the client opts into. Currently ignored. */
      capabilities?: { [key: string]: unknown } | null;
    };
    result: InitializeResult;
  };
  /**
   * Get this document
   * 
   * Returns the OpenRPC document describing this server.
   */
  "rpc.discover": {
    params: Record<string, never>;
    result: { [key: string]: unknown };
  };
  /**
   * Add an action to REAPER's action list
   * 
   * Registers `_REASOCK_<client>_<id>` in the main section. Users can bind it to keys, menus, and toolbars, and those bindings survive restarts. When it runs, this connection receives `action.triggered`. Registering an id this connection already owns returns the existing action. Actions are removed when the connection closes. Always refer to actions by `command`; `commandId` can change between REAPER sessions.
   */
  "action.register": {
    params: {
      /** Unique within this connection. */
      id: string;
      /** Shown in the action list as `ReaSock (<client>): <label>`. */
      label: string;
      /**
       * Give the action an on/off state, shown as a checkmark in menus and a
       * lit toolbar button. It starts off; set it with `action.setState`.
       */
      toggle?: boolean | null;
    };
    result: RegisteredAction;
  };
  /** Remove one of this connection's actions */
  "action.unregister": {
    params: {
      id: string;
    };
    result: Empty;
  };
  /**
   * Turn one of this connection's toggle actions on or off
   * 
   * For actions registered with `toggle: true`. REAPER shows the state as a checkmark in menus and a lit toolbar button. Running the action doesn't change its state by itself: the client decides, usually when it receives `action.triggered`.
   */
  "action.setState": {
    params: {
      id: string;
      on: boolean;
    };
    result: Empty;
  };
  /**
   * Run any main-section action
   * 
   * Runs a built-in action by numeric ID (for example 40182, Item: Select all items) or any named action that is currently in the action list.
   */
  "action.run": {
    params: {
      command: CommandRef;
    };
    result: RanAction;
  };
  /**
   * Start receiving state-change notifications
   * 
   * Adds events to this connection's subscriptions, replacing the options of any it already has. Right after subscribing (or changing options), the connection receives the event once with the current state; after that, only when the state changes. State is checked about 30 times per second, and bursts of changes arrive as one notification per check. Collection events accept `CollectionOptions`.
   */
  "events.subscribe": {
    params: {
      events: Subscription[];
    };
    result: Subscriptions;
  };
  /** Stop receiving notifications */
  "events.unsubscribe": {
    params: {
      events: Subscription[];
    };
    result: Subscriptions;
  };
  /** Get the current project */
  "project.get": {
    params: Record<string, never>;
    result: Project;
  };
  /** Get the play state, edit cursor, and time selection */
  "transport.get": {
    params: Record<string, never>;
    result: Transport;
  };
  /**
   * Get all items, or one track's, a page at a time
   * 
   * Items come in REAPER's order: by track, then position.
   */
  "items.list": {
    params: {
      /** Defaults to 0. */
      offset?: number | null;
      /** Defaults to 256. */
      limit?: number | null;
      /** GUID of a track, to list only its items. */
      track?: string | null;
      /** Include each item's notes. */
      notes?: boolean | null;
      /** Include these extension data keys. */
      ext?: ExtKey[] | null;
    };
    result: ItemsPage;
  };
  /** Get the selected items, a page at a time */
  "items.listSelected": {
    params: {
      /** Defaults to 0. */
      offset?: number | null;
      /** Defaults to 256. */
      limit?: number | null;
      /** Include each item's notes. */
      notes?: boolean | null;
      /** Include these extension data keys. */
      ext?: ExtKey[] | null;
    };
    result: ItemsPage;
  };
  /**
   * Look up items by GUID
   * 
   * Searches the current project.
   */
  "items.get": {
    params: {
      /** Compared case-insensitively. */
      guids: string[];
      /** Include each item's notes. */
      notes?: boolean | null;
      /** Include these extension data keys. */
      ext?: ExtKey[] | null;
    };
    result: ItemsFound;
  };
  /**
   * Place media files on the timeline
   * 
   * Creates items from files, or parts of files, as a single undo point. Every file is checked before anything changes, so if one can't be used, nothing is inserted. Errors about one file (`MediaUnavailable`, or invalid params such as a range past the end of the file) say which file and why in `data`: `{index, path, reason}`. New items get no fades.
   */
  "items.insert": {
    params: {
      /** In the order they're placed. */
      files: InsertFile[];
      /**
       * Where the files start: seconds from the project start, `cursor` for
       * the edit cursor, or `play` for the play position (the edit cursor when
       * stopped). Defaults to `cursor`.
       */
      position?: InsertPosition | null;
      /**
       * Which track: a track's GUID; `current` for the first selected track,
       * else the last touched one, else a new track (what REAPER's own insert
       * uses); `selected` for the first selected track only; or `new`. New
       * tracks go after the first selected track, else after the last touched
       * one, else at the end. Defaults to `current`.
       */
      track?: TrackTarget | null;
      /** How several files are laid out. Defaults to `sequence`. */
      arrange?: Arrange | null;
      /** Seconds between files in a `sequence`. Defaults to 0. */
      gap?: number | null;
      /** Name for tracks this call creates. */
      trackName?: string | null;
      /**
       * The undo point's description. Defaults to "Insert media (ReaSock:
       * <client>)".
       */
      undo?: string | null;
      /**
       * Select the new items, and only them, as REAPER's own insert does.
       * Defaults to true.
       */
      select?: boolean | null;
      /**
       * Move the edit cursor to the end of the last new item. Defaults to
       * false.
       */
      moveCursor?: boolean | null;
      /**
       * Copy the audition track's FX chain onto the new take. Needs exactly one
       * file, `arrange` `sequence`, and `track` given as the GUID of a track
       * other than the audition track. `revision` must still be current.
       */
      copyAuditionFx?: CopyAuditionFx | null;
    };
    result: Inserted;
  };
  /**
   * Change items' notes and extension data
   * 
   * Applies every change as one undo point. Every GUID is checked first, so if one isn't found, nothing changes. Extension data is saved in the project, so writing it marks the project as having unsaved changes: write it in response to something the user did, not whenever a project opens. Like any edit, it's undone by undo.
   */
  "items.set": {
    params: {
      items: ItemChanges[];
      /**
       * The undo point's description. Defaults to "Set item properties
       * (ReaSock: <client>)".
       */
      undo?: string | null;
    };
    result: Empty;
  };
  /**
   * Rename takes, relink their files, and change their extension data
   * 
   * Works like `items.set`, for takes. `path` points a take at another file, such as one that was moved or renamed; peaks for it are built in the background.
   */
  "takes.set": {
    params: {
      takes: TakeChanges[];
      /**
       * The undo point's description. Defaults to "Set take properties
       * (ReaSock: <client>)".
       */
      undo?: string | null;
    };
    result: Empty;
  };
  /** Get an item's takes */
  "takes.list": {
    params: {
      /** GUID of the item. */
      item: string;
      /** Include these extension data keys. */
      ext?: ExtKey[] | null;
    };
    result: Takes;
  };
  /**
   * Get all tracks, a page at a time
   * 
   * In order. The master track is not included.
   */
  "tracks.list": {
    params: {
      /** Defaults to 0. */
      offset?: number | null;
      /** Defaults to 256. */
      limit?: number | null;
    };
    result: TracksPage;
  };
  /**
   * Get the selected tracks, a page at a time
   * 
   * The master track is never included.
   */
  "tracks.listSelected": {
    params: {
      /** Defaults to 0. */
      offset?: number | null;
      /** Defaults to 256. */
      limit?: number | null;
    };
    result: TracksPage;
  };
  /**
   * Look up tracks by GUID
   * 
   * Searches the current project.
   */
  "tracks.get": {
    params: {
      /** Compared case-insensitively. */
      guids: string[];
    };
    result: TracksFound;
  };
  /** Get markers and regions, a page at a time */
  "markers.list": {
    params: {
      /** Defaults to 0. */
      offset?: number | null;
      /** Defaults to 256. */
      limit?: number | null;
    };
    result: MarkersPage;
  };
  /**
   * Take the audition lease on one track
   * 
   * Previews play through the FX chain of `trackGuid`, a normal track in the current project, whose `id` must be `project`. One connection holds the lease at a time; it's never taken from another connection, and it's released by `audition.close` or when the connection closes. Opening changes nothing in the project. Only this connection receives `audition.stateChanged` and `audition.positionChanged`; no subscription is needed. `preventsAnticipativeFx` reports the track's own performance option, read but never changed: when it's off, REAPER renders the track's FX ahead of time and the audition reacts to play, seek and stop with that render-ahead latency (around 200 ms by default).
   */
  "audition.open": {
    params: {
      /** The current project's `id`, from `project.get` or `project.changed`. */
      project: string;
      /**
       * GUID of a normal track (not the master) in that project, whose FX
       * chain previews play through.
       */
      trackGuid: string;
    };
    result: AuditionOpened;
  };
  /**
   * Play a range of a file through the audition chain
   * 
   * Replaces whatever the session is playing. `generation` must be higher than any this session has used. The range is rounded to the file's nearest sample frames. Only existing local audio files are accepted. Once accepted (a fresh generation on a usable session), the generation is used even if the play then fails: what was playing stops, and `audition.stateChanged` reports `stopped` with reason `previewFailed`. No new preview starts while REAPER hasn't confirmed stopping an earlier one (`PreviewFailed`, reason `stopUnconfirmed`). Of several plays and seeks waiting at once, only the latest play runs; the others are answered `StaleGeneration` with reason `superseded`.
   */
  "audition.play": {
    params: {
      session: string;
      /** Higher than any generation this session has used. */
      generation: number;
      /** Absolute path of a local audio file. */
      path: string;
      /** Seconds into the file where the range starts, at least 0. */
      startSec: number;
      /**
       * Seconds into the file where the range ends, after `startSec`, at most
       * the file's length.
       */
      endSec: number;
      /** Loop the range until stopped. */
      loop: boolean;
      /** Linear gain, 0 to 1. */
      gain: number;
    };
    result: AuditionPosition;
  };
  /**
   * Move the playing preview
   * 
   * `positionSec` is seconds into the file, inside the playing range; looping keeps the range. A newer seek waiting at the same time replaces this one.
   */
  "audition.seek": {
    params: {
      session: string;
      /** The generation of the playing preview. */
      generation: number;
      /** Seconds into the file, inside the playing range. */
      positionSec: number;
    };
    result: AuditionPosition;
  };
  /**
   * Stop the preview
   * 
   * Stops feeding the file; the track's FX tails ring out. Doesn't touch the transport. Repeating it is harmless, and every accepted stop moves the session to its generation. Plays and seeks waiting before it are dropped. Works on an invalidated session. If REAPER doesn't confirm the stop, the answer is `PreviewFailed` with reason `stopUnconfirmed`; the stop is retried, and `audition.stateChanged` reports `stopped` once it succeeds.
   */
  "audition.stop": {
    params: {
      session: string;
      /** At least the latest generation this session has used. */
      generation: number;
    };
    result: AuditionStopped;
  };
  /** Open the audition track's FX chain window */
  "audition.showChain": {
    params: {
      session: string;
    };
    result: Empty;
  };
  /**
   * Stop and release the audition lease
   * 
   * The owner receives `audition.stateChanged` with state `invalidated` and reason `closed`. Closing the session this connection closed last succeeds again. While REAPER hasn't confirmed stopping the session's preview, the lease is kept and the answer is `PreviewFailed` with reason `stopUnconfirmed`: the stop is retried every tick, `audition.stateChanged` reports `stopped` once it succeeds, and closing then works. Until then the session never reports `stopped`.
   */
  "audition.close": {
    params: {
      session: string;
    };
    result: Empty;
  };
  /**
   * Main-thread time spent on events and calls
   * 
   * Reports how much of REAPER's main thread ReaSock is using: per timer tick and per event for notifications, and per method for calls.
   */
  "debug.stats": {
    params: {
      /** Start a new measurement window after reading. */
      reset?: boolean | null;
    };
    result: DebugStats;
  };
}

/** Every notification the server sends, with its params. */
export interface Notifications {
  /** One of this connection's actions ran */
  "action.triggered": ActionTriggered;
  /** The play state, edit cursor, or time selection changed */
  "transport.changed": Transport;
  /** A different project is current, or the current one was saved or became dirty */
  "project.changed": Project;
  /** An undoable change happened in the current project */
  "project.edited": ProjectEdit;
  /** The item selection changed, or a selected item changed */
  "items.selectionChanged": ItemsChange;
  /** The track selection changed, or a selected track changed */
  "tracks.selectionChanged": TracksChange;
  /** Where the audition preview is */
  "audition.positionChanged": AuditionPositionChanged;
  /** The audition started, stopped, or became unusable, or its chain changed */
  "audition.stateChanged": AuditionStateChanged;
}

export type MethodName = keyof Methods;
export type NotificationName = keyof Notifications;

/** Application error codes, beyond JSON-RPC's standard ones. */
export const ErrorCode = {
  NotInitialized: -32001,
  AlreadyInitialized: -32002,
  Unauthorized: -32003,
  Overloaded: -32004,
  ActionConflict: -32010,
  UnknownAction: -32011,
  UnknownCommand: -32012,
  RegistrationFailed: -32013,
  NotFound: -32014,
  MediaUnavailable: -32015,
  InvalidSession: -32040,
  AuditionInvalidated: -32041,
  Recording: -32042,
  AuditionBusy: -32043,
  StaleGeneration: -32044,
  NotPlaying: -32045,
  RevisionChanged: -32046,
  PreviewFailed: -32047,
  UnsupportedChain: -32048,
  CopyFailed: -32049,
} as const;
