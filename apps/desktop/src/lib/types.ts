// Shapes of what the Rust side sends and receives (serde, camelCase). Kept by hand next to their
// Rust definitions in omnidl-core (task.rs, options.rs, config.rs, engine.rs, events.rs) and the
// app's settings.rs; numbers are bytes, bytes per second, seconds or Unix milliseconds.

export type TaskKind = 'http' | 'ftp' | 'torrent';

export type TaskStatus = 'queued' | 'probing' | 'downloading' | 'paused' | 'seeding' | 'completed' | 'failed' | 'removed';

export type CategoryFolders = 'none' | 'auto' | 'manual';

export type Category = 'video' | 'audio' | 'document' | 'archive' | 'program' | 'disk_image' | 'image' | 'other';

export type Priority = 'high' | 'normal' | 'low';

export type ErrorCode =
  | 'invalid_url'
  | 'unsupported'
  | 'network'
  | 'timeout'
  | 'tls'
  | 'http_status'
  | 'ftp_reply'
  | 'not_found'
  | 'auth_required'
  | 'forbidden'
  | 'remote_changed'
  | 'insecure_redirect'
  | 'file_missing'
  | 'file_exists'
  | 'checksum_mismatch'
  | 'disk_full'
  | 'io'
  | 'invalid_request'
  | 'internal';

export interface AppError {
  code: ErrorCode;
  message: string;
  status?: number;
}

export type ProxyConfig = { mode: 'system' } | { mode: 'none' } | { mode: 'custom'; url: string };

export interface TaskOptions {
  fileName: string | null;
  connections: number | null;
  /** Tuned while it runs (null: as the settings say, unless `connections` is set). */
  autoConnections?: boolean | null;
  speedLimit: number | null;
  userAgent: string | null;
  referer: string | null;
  cookies: string | null;
  headers: Record<string, string>;
  proxy: ProxyConfig | null;
  /** BitTorrent: indices of the files to download (null: all). */
  onlyFiles: number[] | null;
  /** BitTorrent: keep seeding until stopped, ignoring global seeding limits. */
  keepSeeding?: boolean;
  /** This task's answer to "a file of this name exists" (the settings' otherwise). */
  conflict?: 'rename' | 'overwrite' | null;
  /** The account: FTP (anonymous when null), or HTTP when the server asks for one; a password
   *  in the link moves here. */
  username: string | null;
  password: string | null;
  ftpActive: boolean | null;
  /** FTPS: accept a certificate that does not verify. */
  insecureTls: boolean | null;
  /** The value the finished file should have (checked when it finishes). */
  checksum?: Checksum | null;
  /** HTTP: other addresses of the same file; the connections are spread over them. */
  mirrors?: string[];
  /** HTTP: the sound of a video whose link has only the picture; joined into one MP4. */
  audioSource?: string | null;
  /** HTTP: the file is the answer to a form; the request is this POST (body in base64). One
   *  connection, no resuming. */
  post?: { contentType: string; body: string } | null;
  /** HTTP: of a master HLS playlist, the variant to download (its playlist's address). */
  hlsVariant?: string | null;
}

export type HashAlgo = 'md5' | 'sha1' | 'sha256' | 'sha512';

export interface Checksum {
  algo: HashAlgo;
  hex: string;
}

export interface Task {
  id: string;
  kind: TaskKind;
  source: string;
  finalUrl: string | null;
  saveDir: string;
  fileName: string;
  status: TaskStatus;
  totalBytes: number | null;
  downloadedBytes: number;
  uploadedBytes: number;
  speedBps: number;
  uploadSpeedBps: number;
  etaSecs: number | null;
  /** Peers, for a torrent. */
  connections: number;
  category: Category;
  priority: Priority;
  resumable: boolean;
  options: TaskOptions;
  error: AppError | null;
  createdAt: number;
  startedAt: number | null;
  completedAt: number | null;
  /** Time spent downloading, pauses excluded (ms). */
  activeMs: number;
  /** The highest download speed seen (bytes per second). */
  peakBps: number;
  /** Its place in the list and the queue (the order added in, until moved). */
  sortOrder: number;
}

/** What importing a task list did. */
export interface ImportSummary {
  added: number;
  /** In the list already, or not a link that can be downloaded. */
  skipped: number;
}

export interface ProbeInfo {
  finalUrl: string;
  fileName: string;
  total: number | null;
  resumable: boolean;
  contentType: string | null;
  etag: string | null;
  lastModified: string | null;
  /** A torrent's files in its order (absent for other downloads). */
  files?: ProbeFile[];
}

export interface ProbeFile {
  /** Relative, `/`-separated. */
  path: string;
  size: number;
}

export interface NewTask {
  source: string;
  saveDir: string;
  options: TaskOptions;
  start: boolean;
  probe: ProbeInfo | null;
}

export interface SegmentView {
  start: number;
  end: number | null;
  downloaded: number;
  active: boolean;
}

export interface TaskDetail {
  task: Task;
  segments: SegmentView[];
  path: string;
  torrent?: TorrentDetail;
}

/** Settings › BT › Extra trackers. */
export interface TrackersStatus {
  /** Trackers added to torrents, the user's and the subscribed ones together. */
  count: number;
  /** Trackers in the subscribed lists. */
  fetched: number;
  /** Subscribed addresses, and how many of them were fetched. */
  sources: number;
  ready: number;
  updatedAt: number | null;
}

export interface TorrentDetail {
  infoHash: string;
  name: string;
  pieceSize: number;
  pieces: number;
  files: TorrentFile[];
  peers: PeerInfo[];
  peersSeen: number;
  trackers: string[];
}

export interface TorrentFile {
  index: number;
  path: string;
  size: number;
  /** Verified bytes while the task runs. */
  done: number | null;
  selected: boolean;
}

export interface PeerInfo {
  addr: string;
  client: string | null;
  transport: string;
  downloaded: number;
  uploaded: number;
}

export interface ProgressItem {
  id: string;
  downloaded: number;
  total: number | null;
  speed: number;
  eta: number | null;
  connections: number;
  uploaded: number;
  uploadSpeed: number;
}

export interface Stats {
  downloadSpeed: number;
  uploadSpeed: number;
  running: number;
  seeding: number;
}

export interface ProgressBatch {
  items: ProgressItem[];
  stats: Stats;
}

export type ThemeMode = 'system' | 'light' | 'dark';
export type Density = 'compact' | 'comfortable' | 'spacious';
export type MaterialKind = 'mica' | 'mica-alt' | 'acrylic';

export interface EngineConfig {
  maxConcurrent: number;
  connections: number;
  /** Tune the connections by the speed they bring, up to `autoMaxConnections`. */
  autoConnections: boolean;
  autoMaxConnections: number;
  speedLimit: number | null;
  userAgent: string;
  /** Start with a browser's user agent and switch when a server refuses it; off: `userAgent`. */
  userAgentAuto: boolean;
  proxy: ProxyConfig;
  connectTimeoutSecs: number;
  readTimeoutSecs: number;
  maxRetries: number;
  /** Follow a redirect from https to http. */
  allowInsecureRedirect: boolean;
  conflict: 'rename' | 'overwrite' | 'ask';
  /** Mark finished files as downloaded from the internet (Windows, macOS). */
  markDownloads: boolean;
  resumeOnStartup: boolean;
  syncWrites: boolean;
  seeding: boolean;
  /** 0: no limit. */
  seedRatio: number;
  /** 0: no limit. */
  seedMinutes: number;
  uploadLimit: number | null;
  btPort: number;
  btDht: boolean;
  btUpnp: boolean;
  /** IP filtering: block lists (web addresses or files) and addresses blocked by hand. */
  btIpFilter: boolean;
  btIpFilterLists: string[];
  btBanned: string[];
  /** Trackers added to torrents that are not private: the user's and subscribed lists. */
  btExtraTrackers: boolean;
  btTrackers: string[];
  btTrackersUrls: string[];
  ftpConnections: number;
  ftpActive: boolean;
}

export interface BrowserSettings {
  quickDialog: boolean;
  silentSites: string[];
  httpBridge: boolean;
  httpPort: number;
  httpToken: string;
}

/** What happens once everything is downloaded. */
export type WhenDone = 'nothing' | 'quit' | 'sleep' | 'shutdown';

/** Deleting a task (to the recycle bin): ask whether its files go too, or the answer kept. */
export type RemoveFiles = 'ask' | 'keep' | 'delete';

/** Scheduled downloads: start and stop times (`HH:MM`, local), days (0 = Sunday). */
export interface Schedule {
  start: boolean;
  startAt: string;
  stop: boolean;
  stopAt: string;
  days: number[];
  whenDone: WhenDone;
}

/** A countdown to sleep or shut down, under way. */
export interface PowerPending {
  action: WhenDone;
  seconds: number;
}

export interface Settings {
  /** `auto` (the system's) or a supported language tag. */
  language: string;
  general: {
    /** Closing the main window hides it in the notification area instead of quitting. */
    closeToTray: boolean;
    notifyDone: boolean;
    notifyFailed: boolean;
    /** Global shortcuts (accelerators such as `CommandOrControl+Alt+D`); empty: none. */
    shortcutShow: string;
    shortcutNew: string;
    /** Look for a new version a little after starting. */
    checkUpdates: boolean;
    /** The first-run guide has been through. */
    onboarded: boolean;
    /** A sound when a download finishes: the built-in one, or `soundFile` (WAV) when set. */
    soundDone: boolean;
    soundFile: string;
    /** The floating ball: overall progress above other windows; links dropped on it download. */
    floatBall: boolean;
    /** How the ball is drawn (features/float/Ball.tsx). */
    floatStyle: FloatStyle;
    /** Download links copied anywhere are offered for download. */
    watchClipboard: boolean;
    /** A downloaded `.torrent` file opens the new-download dialog with it. */
    openTorrents: boolean;
    /** Deleting a task: ask whether its files go too, or the remembered answer. */
    removeFiles: RemoveFiles;
  };
  appearance: {
    mode: ThemeMode;
    lightTheme: string;
    darkTheme: string;
    density: Density;
    /** Window material where the system has one. */
    material: boolean;
    /** Windows 11: which material (macOS always uses vibrancy). */
    materialKind: MaterialKind;
    /** `theme`, `system` or `#RRGGBB`. */
    accent: string;
  };
  downloadDir: string;
  /** A folder of its own for a category; one not listed (or empty) goes to `downloadDir`. */
  /** How downloads are sorted into folders by category: not at all, a folder per category in
   *  the download folder (named as the UI names it), or the folders set (`categoryDirs`). */
  categoryFolders: CategoryFolders;
  categoryDirs: Partial<Record<Category, string>>;
  engine: EngineConfig;
  browser: BrowserSettings;
  schedule: Schedule;
}

export interface Bootstrap {
  settings: Settings;
  tasks: Task[];
  version: string;
  defaultDir: string;
  logDir: string;
  /** Started by the browser bridge: keep the main window hidden. */
  background: boolean;
  /** Browsers whose extension has been in touch: [name, Unix ms]. */
  seenBrowsers: [string, number][];
  /** Magnet links and .torrent files the app was opened with. */
  openLinks: string[];
  /** The new-download dialog asked for while this window was being made. */
  newTask: Prefill | null;
  /** The first main window of this run, not one coming back from the notification area. */
  first: boolean;
  /** Window materials exist on this system (Windows 11, macOS). */
  materialSupported: boolean;
  /** The system's accent colour, when known. */
  systemAccent: string | null;
  /** The app starts with the system. */
  autostart: boolean;
  /** The key that seals stored cookies and passwords exists; without it they are stored in plain
   *  text, which the window tells the user about. */
  sealAvailable: boolean;
}

/** A newer version (src-tauri/src/update.rs). */
export interface UpdateInfo {
  version: string;
  /** Release notes, possibly empty. */
  notes: string;
  date: string | null;
}

export interface UpdateProgress {
  downloaded: number;
  total: number | null;
}

export interface MagnetHandler {
  canRegister: boolean;
  registered: boolean;
}

export type BrowserId = 'chrome' | 'edge' | 'firefox' | 'brave' | 'chromium';

export interface BrowserState {
  id: BrowserId;
  name: string;
  detected: boolean;
  registered: boolean;
  ours: boolean;
}

/** The browser integration settings page (src-tauri/src/browser/mod.rs). */
export interface Integration {
  hostPath: string | null;
  bridgeOk: boolean;
  browsers: BrowserState[];
  seen: [string, number][];
  /** Extensions heard from in this run or an earlier one. */
  seenBefore: [string, number][];
  httpRunning: boolean;
  pairingCode: string | null;
  settings: Settings;
}

/** A download the browser handed over, waiting in the quick-download window. */
export interface QuickRequest {
  url: string;
  fileName: string | null;
  size: number | null;
  mime: string | null;
  site: string;
  browser: string | null;
  hasCookies: boolean;
  hasReferer: boolean;
  saveDir: string;
  connections: number;
  options: TaskOptions;
  /** Where the link came from: the browser's extension, the clipboard or the floating ball. */
  origin: 'browser' | 'clipboard' | 'float';
  /** What the server already said (the answer to a form): shown instead of asking again. */
  probe: ProbeInfo | null;
}

export interface QuickDecision {
  action: 'start' | 'later' | 'browser' | 'cancel';
  fileName?: string | null;
  saveDir?: string | null;
  connections?: number | null;
  speedLimit?: number | null;
  remember?: boolean;
  probe?: ProbeInfo | null;
}

/** What the new-download dialog opens with (a batch from the browser). */
export interface Prefill {
  text: string;
  referer?: string | null;
  cookies?: string | null;
  userAgent?: string | null;
}

export const emptyOptions = (): TaskOptions => ({
  fileName: null,
  connections: null,
  speedLimit: null,
  userAgent: null,
  referer: null,
  cookies: null,
  headers: {},
  proxy: null,
  onlyFiles: null,
  username: null,
  password: null,
  ftpActive: null,
  insecureTls: null,
  checksum: null,
});

/** What the floating ball shows. */
/** The floating ball's looks. */
export type FloatStyle = 'classic' | 'liquid' | 'comet' | 'aurora';

export interface FloatState {
  busy: boolean;
  /** Overall percent of the running downloads, when their sizes are known. */
  percent: number | null;
  /** Bytes per second. */
  speed: number;
}
