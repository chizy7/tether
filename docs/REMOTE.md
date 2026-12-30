# Remote: watching and answering a run from a phone

Design for `tether-link`, `proto/remote.proto` and `proto/relay.proto`. This
is the exact text v0.7 implements; the proto files are created from the
blocks below, and a difference between this page and a `.proto` file is a
bug in one of them. Status: agreed 2026-12-05, with the decisions recorded
at the end. The daemon's side, both protocols and `tether-link` are in the
tree and tested end to end against the relay stub and a stand-in phone
(PRs 1 to 5 of the v0.7 checklist). The hosted relay and the app are not
released. The guide for a person using it is
[Watching a run from your phone](remote-phone.md).

The phone app (`tether-apps`, closed, separate repo) talks to Tether through
four hops:

```
iOS app  <-->  relay  <-->  tether-link  <-->  tetherd (gRPC, Unix socket)
```

- **tether-link** is an open crate in this workspace. It runs beside the
  daemon, dials out to the relay, and serves the phone a projected view of
  the trace: step summaries first, blobs on demand. It keeps no run state;
  everything it shows is derived from the trace.
- **The relay** routes ciphertext between a paired phone and link and sends
  push notifications. It is the app's hosted service and is not in this
  repo, but the link must speak its protocol, so that protocol is.
- Traffic is end-to-end encrypted phone to link (Noise). The relay never
  sees a frame.
- The phone can answer asks the policy raised, halt a run, and resume a
  halted one. It cannot widen policy and nothing it sends becomes a command
  line. Every `policy.answer` records which device signed it.

## What the daemon changes

| Change | Today | v0.7 |
| --- | --- | --- |
| `ListRuns` | none | live runs from memory, finished ones from the trace directory, one `RunSummary` each |
| `Events` | streams from line 0 | `EventsRequest.from_seq` |
| lifetime | `--idle-secs N` exits after N idle seconds | `--idle-secs 0` never exits |
| who may answer | only the holder of the run's `answer_token` from `CreateRun` | also the holder of the operator credential, `<dir>/operator.token`, written 0600 by the daemon at start |
| `answered_by` | ignored, recorded as `"operator"` | with the operator credential, taken from the request as `link:<device_id>`; agent callers still cannot set it |
| `Resume` | CLI only | `Resume(run_id, answer?)` RPC: answers the pending ask if given, then continues from the last checkpoint |
| `AskAnswer.note` | none | recorded in `policy.answer.data.note`; on a deny, part of the reason the agent sees |

The `policy.answer` event gains `device`, `signature`, `signature_alg` and
`note` inside `data`. The envelope is unchanged; `TRACE_FORMAT.md` lists the
fields as optional and additive. **This is a stop-and-ask change** by
`CLAUDE.md`: the PR that makes it says so in its description.

`tether run --script` runs in process and answers at the terminal; the daemon
never sees those asks, so the phone cannot answer them. Runs through the
SDKs and `tether run -- <command>` are daemon runs and are covered.

The link holds one daemon connection per project directory it is
configured with. `RunSummary.project_id` is how the phone groups runs.

## remote.proto 0.5.0

Phone to link. Frames on one relayed stream, not a gRPC service: the relay
is a message router and the app wants one connection with request ids and
pushes. Timestamps are RFC 3339 strings as in the trace. Money is
micro-dollars in `int64`. Package `tether.remote.v1`; additive changes bump
the minor, a break is a new package.

```protobuf
syntax = "proto3";

package tether.remote.v1;

// Phone <-> tether-link, carried by the relay as ciphertext.
// Protocol version 0.5.0, also in Hello. Additive changes bump the minor;
// a break is package v2.

// ---------- transport ----------

// What relay.proto's Envelope.ciphertext holds, phone<->link. A Packet is
// not itself encrypted; what it carries is. Exactly one field is set.
message Packet {
  bytes handshake = 1;           // one Noise handshake message: 1, 2 or 3 of XX, in order
  repeated bytes transport = 2;  // Noise transport messages, in order; their plaintexts joined are one Frame
}

// A Frame encrypted phone<->link in the Noise transport (live session).
// The relay carries it inside relay.proto's Envelope and never sees inside.
message Frame {
  uint64 id = 1;               // request id; a Response echoes it; a Push uses 0
  oneof body {
    Request request = 2;
    Response response = 3;
    Push push = 4;
  }
}

message Request {
  oneof kind {
    Hello hello = 1;
    ListRuns list_runs = 2;
    GetRun get_run = 3;
    WatchRuns watch_runs = 4;    // fleet feed: RunSummary pushes for every run
    Tail tail = 5;               // one run's step feed
    StopTail stop_tail = 6;
    GetSteps get_steps = 7;      // page through summaries
    GetStep get_step = 8;        // one step's detail
    GetBlob get_blob = 9;
    ListAsks list_asks = 10;
    Answer answer = 11;
    Halt halt = 12;
    Resume resume = 13;          // continue a halted run from its last checkpoint
    Fork fork = 20;              // a new run from the end of a step of this one
    AmendBudget amend_budget = 21;
    Launch launch = 22;          // UNSUPPORTED from a link that has no launch specs
    Steer steer = 23;            // a note to the run's agent
  }
}

message Response {
  oneof kind {
    Error error = 1;
    HelloAck hello_ack = 2;
    RunList run_list = 3;
    RunSummary run = 4;
    Empty empty = 5;
    TailAck tail_ack = 6;
    StepList steps = 7;
    StepDetail step = 8;
    Blob blob = 9;
    AskList asks = 10;
    RunSummary resumed = 11;     // the run after Resume, state RUNNING
    SteerResult steered = 12;
    AmendResult amended = 13;
    RunSummary forked = 14;      // the new run after Fork, parent_run_id set
    RunSummary launched = 15;    // the new run after Launch
  }
}

// Unsolicited. RunSummary flows while WatchRuns is on; StepSummary while a
// Tail is open for that run; Ask, BudgetState and LinkState always.
message Push {
  oneof kind {
    RunSummary run = 1;
    StepSummary step = 2;
    Ask ask = 3;                 // new, answered or expired
    BudgetState budget = 4;
    LinkState link = 5;
    PairResult pair = 6;         // pairing only: the first Frame after the handshake
  }
}

message Empty {}

message Error {
  enum Code {
    UNKNOWN = 0;
    NOT_FOUND = 1;
    UNAUTHORIZED = 2;            // device not paired, bad signature, stale or replayed nonce
    DAEMON_OFFLINE = 3;
    ALREADY_ANSWERED = 4;
    EXPIRED = 5;                 // the ask timed out and the run is not resumable
    NOT_HALTED = 6;              // Resume on a run that is not halted
    UNSUPPORTED = 7;             // the link is older than the phone expects
    FAILED_PRECONDITION = 8;     // Steer, AmendBudget or Fork that the run cannot take as it is; message says why
  }
  Code code = 1;
  string message = 2;
}

// ---------- session ----------

message Hello {
  string protocol_version = 1;   // the phone's
  string device_id = 2;
  string app_version = 3;
}

message HelloAck {
  string protocol_version = 1;   // the link's; the phone refuses on major mismatch
  string link_version = 2;
  string tether_version = 3;
  string host_name = 4;
  repeated Project projects = 5;
  int64 server_time_unix = 6;    // so the phone can bound issued_at on Halt, Resume and the steering requests
}

message Project {
  string id = 1;                 // stable hash of the directory path
  string name = 2;               // directory name
  bool daemon_online = 3;
  repeated Agent agents = 4;     // what a Launch can start here: the [[agent]] tables of the project's tether.toml, in file order. Empty for a file with none, or one that does not parse
}

// One [[agent]] table, for a list to pick from. Launch.name is `name`.
message Agent {
  string name = 1;
  string command = 2;            // the table's command line, for showing only: nothing the phone sends changes it
}

message LinkState {
  string project_id = 1;
  bool daemon_online = 2;
}

// ---------- runs ----------

enum RunStateKind {
  RUN_STATE_UNKNOWN = 0;
  CREATED = 1;
  RUNNING = 2;
  SUSPENDED = 3;                 // waiting on an ask
  HALTED = 4;                    // resumable
  FINISHED = 5;
}

message ListRuns {
  string project_id = 1;         // empty = all projects
  repeated RunStateKind states = 2;
  uint32 limit = 3;
  string after = 4;              // cursor from RunList.next
}

message RunList {
  repeated RunSummary runs = 1;
  string next = 2;
}

message GetRun { string run_id = 1; }

// Fleet feed. One per session; the link pushes a RunSummary whenever a run
// appears, changes state, finishes a step or raises an ask.
message WatchRuns {
  string project_id = 1;         // empty = all
  bool stop = 2;
}

message RunSummary {
  string run_id = 1;
  string project_id = 2;
  string agent = 3;              // from run.created
  string model = 4;
  RunStateKind state = 5;
  string state_reason = 6;       // the last run.state reason, e.g. a budget name
  string started_at = 7;
  string updated_at = 8;         // ts of the last event
  uint32 steps = 9;
  uint64 last_seq = 10;
  StepSummary last_step = 11;    // summary only; what the fleet row shows
  BudgetState budget = 12;
  uint32 pending_asks = 13;
  bool model_only = 14;          // --endpoint without a tool hook
  string parent_run_id = 15;     // v0.8 Fork
  uint32 parent_step = 16;
  string sandbox = 17;           // process | docker | firecracker
  bool can_snapshot = 18;
  bool resumable = 19;           // HALTED with a checkpoint the link can resume from
  bool steerable = 20;           // its agent reads notes and is there to read one now; Steer is refused otherwise
  bool forkable = 21;            // Fork can start from a step of it; never for a run whose agent ran its own tools
  bool rerunnable = 22;          // Fork with rerun has a program to start: launched from an [[agent]] table the project's file still has, with its tools run by Tether
  bool rerun = 23;               // the agent's program run again, answered from parent_run_id up to parent_step; such a fork holds all its events itself
}

message BudgetState {
  uint64 tokens_used = 1;  uint64 tokens_limit = 2;        // 0 limit = none
  int64 usd_used_micros = 3; int64 usd_limit_micros = 4;
  uint64 wall_secs_used = 5; uint64 wall_secs_limit = 6;
  uint64 tool_calls_used = 7; uint64 tool_calls_limit = 8;
  // Derived by the link over the last five steps; 0 when fewer than two.
  int64 usd_per_minute_micros = 9;
  uint32 secs_to_usd_cap = 10;   // 0 = no cap or no rate
}

// ---------- tail and steps ----------

message Tail {
  string run_id = 1;
  uint64 from_seq = 2;           // resume; 0 = from the start
  uint32 max_steps = 3;          // cap on TailAck.steps; the link returns the LAST n; 0 = link default (200)
}

message TailAck {
  uint64 last_seq = 1;
  repeated StepSummary steps = 2;
  uint32 first_step = 3;         // of steps[0]; if > 1 use GetSteps for earlier ones
}

message StopTail { string run_id = 1; }

message GetSteps {
  string run_id = 1;
  uint32 from_step = 2;          // inclusive
  uint32 limit = 3;
}

message StepList {
  repeated StepSummary steps = 1;
  uint32 total_steps = 2;
}

enum StepKind {
  STEP_KIND_UNKNOWN = 0;
  REASONING = 1;
  READ = 2;
  EDIT = 3;
  RUN = 4;
  TOOL = 5;                      // an external tool the link cannot classify
  ASK = 6;
  HALT = 7;
}

// One agent turn. Derived from trace events by the link; never written back.
message StepSummary {
  string run_id = 1;
  uint32 step = 2;
  StepKind kind = 3;
  repeated StepKind also = 4;
  string title = 5;              // "Edit src/main.rs", "Run cargo test", first reply line for REASONING
  string detail = 6;
  uint32 tool_calls = 7;
  uint32 denied = 8;
  int64 cost_usd_micros = 9;
  int64 cumulative_usd_micros = 10;
  uint64 tokens = 11;
  string started_at = 12;
  uint32 duration_ms = 13;
  uint64 first_seq = 14;
  uint64 last_seq = 15;
  repeated Marker markers = 16;
}

message Marker {
  enum Kind { MARKER_UNKNOWN = 0; ASKED = 1; DENIED = 2; COST_SPIKE = 3; DIVERGED = 4; CHECKPOINT = 5; AMENDED = 6; FORKED = 7; }
  Kind kind = 1;
  string note = 2;
  bool derived = 3;              // always true in this version
}

message GetStep { string run_id = 1; uint32 step = 2; }

message StepDetail {
  StepSummary summary = 1;
  string model_text = 2;         // truncated at the inline cap
  string model_text_blob = 3;    // hash when truncated
  repeated ToolCallView tools = 4;
  repeated EventRef events = 5;
}

message ToolCallView {
  uint64 call_seq = 1;
  string name = 2;
  string server = 3;
  string args_json = 4;          // full arguments up to the inline cap (32 KB), else empty
  string args_blob = 5;          // hash when over the cap
  string decision = 6;           // allow | deny | ask
  string rule = 7;
  string reason = 8;
  bool is_error = 9;
  string result_preview = 10;
  string result_blob = 11;
  uint32 duration_ms = 12;
}

message EventRef {
  uint64 seq = 1;
  string type = 2;
  string ts = 3;
  string summary = 4;
}

message GetBlob {
  string hash = 1;               // blake3:...
  uint64 offset = 2;
  uint32 limit = 3;              // bytes; the link caps at 256 KB
}

message Blob {
  string hash = 1;
  uint64 total_bytes = 2;
  uint64 offset = 3;
  bytes data = 4;
  string content_type = 5;
}

// ---------- asks ----------

message ListAsks { string project_id = 1; }

message AskList { repeated Ask asks = 1; }

enum Reversible {
  REVERSIBLE_UNKNOWN = 0;
  YES = 1;
  VIA_SNAPSHOT = 2;
  NO = 3;
}

message BlastRadius {
  repeated string touches = 1;
  string where = 2;
  Reversible reversible = 3;
  bool estimate = 4;             // always true
}

// An Ask carries a nonce that is valid for this device until the ask is
// answered. An expired ask on a halted, resumable run stays listed: it
// remains in ListAsks with status EXPIRED and keeps receiving fresh nonces,
// so Resume's inline Answer can verify. Every delivery in a live session
// (ListAsks, Tail, Push) carries a fresh nonce and the newest one wins. A
// push notification never carries a nonce: answering always starts with a
// live session and a ListAsks.
message Ask {
  string run_id = 1;
  uint64 subject_seq = 2;
  uint32 step = 3;
  string prompt = 4;             // from policy.ask
  string tool = 5;
  string server = 6;
  string args_json = 7;          // full arguments up to the inline cap; a person approving reads all of it
  string args_blob = 8;          // hash when over the cap
  string rule = 9;
  string raised_at = 10;
  string expires_at = 11;
  string on_timeout = 12;        // halt | deny
  BlastRadius blast = 13;
  enum Status { OPEN = 0; ANSWERED = 1; EXPIRED = 2; }
  Status status = 14;            // EXPIRED on a resumable run is still answerable through Resume
  string answered_by = 15;       // link:<device_id> once answered
  bytes nonce = 16;              // 16 bytes, single use, this device
}

// Signed by the device's signing key (SigningAlg from pairing). The link
// verifies, then calls tetherd with the operator credential and passes
// device, note and signature through to policy.answer.
message Answer {
  string run_id = 1;
  uint64 subject_seq = 2;
  bool allow = 3;
  string note = 4;               // optional; on deny the agent sees it in the failed result
  string device_id = 5;
  bytes nonce = 6;               // from the Ask
  bytes signature = 7;           // over SignedBytes("answer", ...)
}

message Halt {
  string run_id = 1;
  string reason = 2;
  string device_id = 3;
  int64 issued_at_unix = 4;      // link rejects beyond 5 minutes of its clock
  bytes nonce = 5;               // 16 random bytes; link keeps a replay cache for 10 minutes
  bytes signature = 6;           // over SignedBytes("halt", ...)
}

// Continue a halted run from its last checkpoint under the same policy.
// The usual case: an ask expired, the run halted, the person answers later.
// If `answer` is set the pending ask is answered first, then the run resumes.
message Resume {
  string run_id = 1;
  Answer answer = 2;             // optional
  string device_id = 3;
  int64 issued_at_unix = 4;
  bytes nonce = 5;
  bytes signature = 6;           // over SignedBytes("resume", ...)
}

// ---------- steering ----------
// Steer, AmendBudget, Fork and Launch are signed as Halt is: issued_at_unix
// within 5 minutes of the link's clock, a random 16-byte nonce the link
// remembers for 10 minutes. The link verifies, then calls tetherd with the
// operator credential and passes the device and the signature through to
// the event that records what was done. Each goes through the run's policy
// there, so a phone cannot do what the policy file would not let a
// terminal do.

// A note to the run's agent. A channel and never an injection: the agent
// reads its notes when its own loop asks for them, and Tether puts a note
// in no model request. Only a run with RunSummary.steerable takes one.
message Steer {
  string run_id = 1;
  string text = 2;               // not empty; at most 4096 bytes
  string device_id = 3;
  int64 issued_at_unix = 4;
  bytes nonce = 5;
  bytes signature = 6;           // over SignedBytes("steer", ...)
}

// How a Steer came out. A refusal by policy is an outcome and not an
// Error: it is in the trace, text and all, like the note that was posted.
message SteerResult {
  bool posted = 1;               // recorded as a steer.note, waiting for the agent
  string note_id = 2;            // when posted
  uint64 seq = 3;                // of the tool.call that records the posting
  string rule = 4;               // the rule that decided; empty when none matched
  string reason = 5;             // why not, when not posted
}

// Change one budget limit of a run that is going.
message AmendBudget {
  string run_id = 1;
  string field = 2;              // max_tokens | max_usd | max_wall_secs | max_tool_calls
  int64 to = 3;                  // the new limit; max_usd in millionths of a dollar, as BudgetState has it. More than 0: an amend changes a limit and removes none
  string note = 4;               // optional; recorded on the budget.amend
  string device_id = 5;
  int64 issued_at_unix = 6;
  bytes nonce = 7;
  bytes signature = 8;           // over SignedBytes("amend", ...)
}

// How an AmendBudget came out. A refusal by policy is an outcome, as for
// SteerResult.
message AmendResult {
  bool amended = 1;              // recorded as a budget.amend; the limit is the new one
  uint64 seq = 2;                // of the tool.call that records the amend
  string rule = 3;
  string reason = 4;             // why not, when not amended
}

// Start a new run from the end of a step of another, under the same policy
// and from what the parent had used of its budgets. The parent is left as
// it is. There is no policy field: no request from a phone edits policy.
//
// With `rerun` the fork is the agent's own program, started again from the
// [[agent]] table the parent was launched from: it is answered from the
// parent's trace to the end of `step` and asks live from the step after.
// Only for a run whose RunSummary.rerunnable is set. Such a request is
// signed as another kind, which covers `task`, so the signature of a plain
// fork is never the signature of one that starts a program.
message Fork {
  string run_id = 1;             // the parent
  uint32 step = 2;               // the last step the fork keeps; it goes live at the step after
  string note = 3;               // why. Without rerun: not empty, recorded on the fork as a steer.note, which is the event that says which device made it. With rerun: for the agent, which reads it at the step after; may be empty, and is refused for a run that was not steerable
  string device_id = 4;
  int64 issued_at_unix = 5;
  bytes nonce = 6;
  bytes signature = 7;           // over SignedBytes("fork", ...); with rerun, over SignedBytes("fork_rerun", ...)
  bool rerun = 8;                // from 0.5.0
  string task = 9;               // only with rerun: the task the parent was launched with, given again as TETHER_TASK. Checked against the SHA-256 in the parent's trace; another task is refused. Empty starts the program with none
}

// Start a run of an agent the project's tether.toml names. The command
// line is the file's; `task` reaches the program as TETHER_TASK and is
// spliced into nothing. The answer is the new run's summary, whatever its
// policy said of the call tether.launch: a run that was refused is
// FINISHED at once, with a state_reason that starts "launch refused".
message Launch {
  string project_id = 1;
  string name = 2;               // of the [[agent]] table
  string task = 3;
  string device_id = 4;
  int64 issued_at_unix = 5;
  bytes nonce = 6;
  bytes signature = 7;           // over SignedBytes("launch", ...)
}

// ---------- push payloads ----------
// What a sealed push holds: enough to show a notification and nothing to
// act on. Sealed with HPKE to the device's push key; see the design page.

message SealedPush {
  int64 sent_at_unix = 1;        // the extension ignores anything older than 1 hour
  uint64 counter = 2;            // per device, increasing; the app ignores a repeat
  oneof kind {
    AskPush ask = 3;
    RunStatePush run_state = 4;
    BudgetPush budget = 5;
    Empty wake = 6;
  }
}
message AskPush { string run_id = 1; uint64 subject_seq = 2; string tool = 3; string title = 4; string expires_at = 5; }
message RunStatePush { string run_id = 1; RunStateKind state = 2; string reason = 3; string agent = 4; }
message BudgetPush { string run_id = 1; BudgetState budget = 2; string agent = 3; }

// ---------- pairing ----------
// The QR code carries PairOffer. The phone replies PairRequest to the link
// through the relay. The phone shows a six-digit code derived from the Noise
// handshake hash; the person types it into the terminal on the machine. No
// yes/no prompt: a wrong code ends the pairing.

enum SigningAlg {
  SIGNING_ALG_UNKNOWN = 0;
  ECDSA_P256_SHA256 = 1;         // Secure Enclave on iOS; DER-encoded signature
  ED25519 = 2;                   // other platforms
}

message PairOffer {
  string relay_url = 1;
  string link_device_id = 2;
  bytes link_static_pubkey = 3;  // Noise static X25519
  string offer_token = 4;        // from the relay, single use, 10 minutes
  string host_name = 5;
}

message PairRequest {
  string offer_token = 1;
  string device_id = 2;
  bytes device_static_pubkey = 3;    // Noise static X25519, Keychain
  SigningAlg signing_alg = 4;
  bytes device_signing_pubkey = 5;   // SEC1 uncompressed for P-256; 32 bytes for Ed25519
  bytes device_push_pubkey = 6;      // X25519 for HPKE push encryption; in the shared Keychain group so the notification extension can read it
  string device_name = 7;
  string platform = 8;               // ios | android
}

message PairResult {
  bool accepted = 1;
  string reason = 2;
}
```

### Signed bytes

`SignedBytes(kind, fields)` is, in order:

1. The ASCII string `tether-remote-v1/`, then `kind`, then one zero byte.
2. Each field in the order below. Strings are UTF-8 with a 4-byte
   big-endian length prefix. Booleans are one byte, `0` or `1`. 64-bit
   integers are 8 bytes big-endian (two's complement for signed). Byte
   fields have a 4-byte big-endian length prefix.

The result is hashed with SHA-256 and the hash is signed. For
`ECDSA_P256_SHA256` the signature is DER-encoded; for `ED25519` it is the
64-byte signature over the hash.

| kind | fields, in order |
| --- | --- |
| `answer` | `run_id`, `subject_seq`, `allow`, `note`, `device_id`, `nonce` |
| `halt` | `run_id`, `reason`, `device_id`, `issued_at_unix`, `nonce` |
| `resume` | `run_id`, `device_id`, `issued_at_unix`, `nonce`, then one byte `1` followed by the inner `Answer.signature` as a byte field when `answer` is set, else one byte `0` |
| `steer` | `run_id`, `text`, `device_id`, `issued_at_unix`, `nonce` |
| `amend` | `run_id`, `field`, `to`, `note`, `device_id`, `issued_at_unix`, `nonce` |
| `fork` | `run_id`, `step`, `note`, `device_id`, `issued_at_unix`, `nonce` |
| `fork_rerun` | `run_id`, `step`, `note`, `task`, `device_id`, `issued_at_unix`, `nonce` |
| `launch` | `project_id`, `name`, `task`, `device_id`, `issued_at_unix`, `nonce` |

Two of the fields are integers that need a word. `AmendBudget.to` is an
`int64`, 8 bytes: for `max_usd` it is millionths of a dollar, as every
amount in this protocol is, so what is signed is a whole number and never a
float. `Fork.step` is a `uint32` in the message and 8 bytes here, as every
integer in `SignedBytes` is.

A `Fork` is signed as one of two kinds, by its `rerun`: `fork` without it,
`fork_rerun` with it. `rerun` itself is not a field of either, since the
kind says it. So the signature of a plain fork is never the signature of a
request that starts a program, and the task such a request carries is in
what was signed, as a launch's is. `fork` is byte for byte what it was in
0.3.0: 0.5.0 changed no signed bytes that existed, and added a kind.

`proto/remote-vectors.json` holds test vectors: for each kind, the input
fields, the exact bytes as hex, the SHA-256, and a signature with a fixed
test key for each algorithm. The link's tests and the app's tests both run
against that file.

### Nonces and replay

- An `Ask`'s nonce is 16 random bytes, issued per device per delivery in a
  live session; the newest issued nonce for that ask and device is the one
  that verifies. It is consumed by a successful `Answer` or `Resume`.
- An expired ask on a run that halted and is resumable stays in `ListAsks`
  with `status = EXPIRED` and keeps receiving nonces. An expired ask on a
  run whose rule said `on_timeout = "deny"` is gone: the call was denied.
- `Halt` and `Resume` carry `issued_at_unix` and a random 16-byte nonce; the
  link rejects a timestamp more than 5 minutes from its clock and keeps the
  nonces it has seen for 10 minutes.
- `Steer`, `AmendBudget`, `Fork` and `Launch` are checked as `Halt` is, and
  against the same record of nonces: one a device has used for any of them
  is spent for all of them. The nonce is spent once the signature holds,
  whatever the daemon then says, so a request that is sent again is made
  again with a new nonce and signed again. That is what makes a second
  note, a second amend or a second fork something a person did twice.
- Noise transport messages have their own nonces; a replayed `Envelope`
  fails to decrypt.
- Pushes carry no nonce and nothing to act on; the app dedupes on
  `counter`.

## Sessions

How a `Frame` crosses the relay, exactly:

- What an `Envelope` carries in `ciphertext` is one `remote.Packet`: either
  one Noise handshake message or the transport messages of one `Frame`.
- The phone starts every session. It sends message 1 of
  `Noise_XX_25519_ChaChaPoly_SHA256` with the prologue
  `tether-remote-v1/noise`, the link answers with message 2, the phone
  sends message 3. The phone checks that the link's static key is the one
  from the QR code; the link checks that the phone's is the one stored for
  the device the relay says the envelope is from (`Envelope.from_device`).
  A handshake that proves another key gets no session and no answer.
- After the handshake a `Frame` is encoded, cut into pieces of at most
  65519 bytes, and each piece sealed as one Noise transport message, in
  order, in `Packet.transport`. The receiver opens them in order and joins
  the plaintexts. The link refuses a frame over 1 MiB.
- The first request of a session is `Hello`. Until it is answered every
  other request gets `UNAUTHORIZED`. A `Hello` whose `protocol_version`
  has another major number gets `UNSUPPORTED`.
- A session ends when either side's connection to the relay does, when
  the relay answers an `Envelope` with `PEER_OFFLINE`, when a packet does
  not open, or when the device is revoked. Nothing is carried over: the
  phone connects, shakes hands and says `Hello` again, and nonces issued
  in the old session no longer verify. A handshake message 1 from a device
  with a live session replaces that session.
- Watches and tails belong to the session. Events that were in a run's
  trace before the link was started are shown and are not news: no `Ask`
  push and no notification goes out for them. `ListAsks` returns them.
- A refused `Answer`, `Halt`, `Resume`, `Steer`, `AmendBudget`, `Fork` or
  `Launch` says `UNAUTHORIZED` and no more. Which check failed is in the
  link's log on its own machine. That is for the checks of who is asking.
  A request that is who it says and cannot be done says why:
  `FAILED_PRECONDITION` carries the daemon's own words, and a refusal by
  the run's policy is not an error at all but the result, with the rule
  and its reason.

`proto/remote-session-vectors.json` holds test vectors for everything on
this page that comes before a signature, so a phone can be built with no
link to talk to: the QR code's text for a `PairOffer`; two whole
handshakes with fixed static and ephemeral keys, message by message, one
of them a pairing with its `PairRequest` and `PairResult`; the handshake
hash and the six digits it gives; `Frame`s sealed in both directions,
among them one cut in two and one that is empty; and sealed pushes with
the key that opens them. `scripts/remote_session_vectors.py` writes the
file from its own Noise and HPKE, worked out from their specifications,
and the link's tests reproduce it with the `snow` and `hpke` crates. CI
runs both.

## Unknown values

"Additive within a major" means a phone will meet values it does not know:
a newer link sends an enum value or a field that was added in a later
minor. The rule, for both sides: **an unknown value never hides data and
never makes an action more permissive.** Display degrades to a generic
form; actions fail closed; the record stays complete.

| Where | Unknown value is | Why |
| --- | --- | --- |
| `RunStateKind` in `RunSummary`, `RunState`, `RunStatePush` | Shown. The run appears in the fleet with the label "state N" and `state_reason` as its text, grouped with active runs. `Halt` stays available (it only stops things). `Answer` is available only for asks the run lists; `Resume` only when `resumable` is true, which is a bool and never unknown | A run that vanishes from the phone because the link grew a state is the one failure the app exists to prevent |
| `StepKind` | Shown as `TOOL` with the step's `title`, `cost` and seqs intact; never dropped | The scrubber's job is every step |
| `StepKind` in `also` | Left out | A hint |
| `Marker.Kind` | Left out | A hint, and `derived` anyway |
| `Ask.Status` | The ask is shown, read-only, with "update the app to act on this"; no `Answer` or `Resume` is sent for it | An action against a status the phone cannot read must not be guessed at |
| `on_timeout` (a string) | Shown as its text | |
| `Reversible` | Treated as `REVERSIBLE_UNKNOWN`: the strongest confirmation the app has | Conservative by construction |
| `ToolCallView.decision` (a string) | Shown as its text | |
| `Error.Code` | The generic error, with `message` shown verbatim | The message is written for a person |
| `SealedPush.kind` (notification extension) | A generic notification: "activity on \<agent>" if `agent` is readable, else "activity on a run"; never silently dropped | A push that is dropped is an ask nobody saw |
| `PushKind` at the relay | Delivered at the default interruption level | The relay only routes |
| `Request.kind` at the link | `UNSUPPORTED` | The link is older than the phone; the phone shows "update tether-link" |
| `Push.kind` at the phone | Ignored and logged once | |
| Any unknown field | Ignored, as protobuf does | |

Two more rules that follow from it:

- When a phone sees a `HelloAck.protocol_version` with a higher minor than
  its own, or meets any unknown value, it shows one banner per session:
  "tether-link is newer than this app; some details may show generically."
  It keeps working.
- The session vectors (`proto/remote-session-vectors.json`) carry one
  `RunSummary` with `state = 42` and `last_step.kind = 42`, one `Ask` with
  `status = 42`, and one `SealedPush` whose `kind` is an unknown field
  number, so a phone's mapper is tested against them, not against the
  happy path alone. CI checks the link reads them without error.
- From 0.3.0 the same vectors carry the other direction: one `Request` for
  each frame 0.3.0 added (`request_steer`, `request_amend`, `request_fork`,
  `request_launch`), with the signature of the vector of the same kind in
  `remote-vectors.json`. To a link from before 0.3 each is a `Request` with
  no kind, which it answers `UNSUPPORTED`. A phone that gets `UNSUPPORTED`
  for one of them says "update tether-link" and takes nothing to have been
  done. It can tell beforehand: `HelloAck.protocol_version` below 0.3 means
  the link has none of the four, and the app hides the controls.
- 0.4.0 added one field, `Project.agents`. A phone from before it does not
  have the field and ignores it; it can still send a `Launch` with a name
  typed by hand. A link from before it sends no `agents`, which a phone
  reads as a project with nothing to launch: from a link of 0.3.0 that is
  also true, since that link answers every `Launch` with `UNSUPPORTED`.
- 0.5.0 added two fields to `Fork`, `rerun` and `task`, two to
  `RunSummary`, `rerunnable` and `rerun`, and the signed kind `fork_rerun`.
  A phone from before it sends neither field, signs `fork` as it always
  did, and is served as before. A link from before it does not have the
  fields, so it reads a `Fork` with `rerun` as a plain one and checks its
  signature as `fork`: that does not hold, it answers `UNAUTHORIZED`, and
  no plain fork is made where a rerun was asked for. The session vectors
  carry that request as `request_fork_rerun`. The phone can tell
  beforehand: such a link sets `rerunnable` on no run, so the control is
  never offered.
- A phone from before 0.3 meets three new things from a 0.3 link. The
  markers `AMENDED` and `FORKED` are left out, as any unknown marker is.
  `RunSummary.steerable` and `forkable` are fields it does not have and
  ignores. `FAILED_PRECONDITION` it never sees, since only the requests it
  does not send are answered with it.

The rule itself added nothing to the wire. What 0.3.0 added is in
[v0.8](#v08-it-steers).

## Versions and tags

Three numbers, and they are not the same number:

- **Each protocol file has its own version**, in its header comment and in
  its hello: `remote.proto` in `Hello` and `HelloAck`, `relay.proto` in
  `RelayHello` and `RelayHelloAck`. A change that adds to the wire (a field,
  a message, an enum value) bumps the second number and sets the third to
  zero. A change that adds nothing to the wire and only pins down what was
  loose (a comment, a rule in this document) bumps the third.
- **Nothing inside a package breaks.** A break is a new package
  (`tether.remote.v2`, `tether.relay.v2`), so two versions in one package
  are compatible by construction. Only the first number is ever compared,
  by anyone; the second and third are for people reading a log. A side that
  meets a higher second number than its own carries on, and
  [Unknown values](#unknown-values) says what it does with what it does
  not know.
- **The tag `remote-proto/vX.Y.Z` is its own series** over everything the
  app pins in `proto/`: both protocol files and both vectors files. Its
  last number goes up by one each time any of them changes, so it matches
  neither file's version and is not meant to. `remote-proto/v0.2.5` is
  `remote.proto` 0.2.1 with `relay.proto` 0.2.1, and `remote-proto/v0.2.6`
  is `remote.proto` 0.3.0 with the same `relay.proto`, and
  `remote-proto/v0.2.7` is `remote.proto` 0.4.0, still with that
  `relay.proto`, and `remote-proto/v0.2.8` is `remote.proto` 0.5.0 with
  it.

`remote.proto` 0.2.1 and `relay.proto` 0.1.1 each added to the wire and
bumped the third number. That was before this rule was written down, and
they are not renumbered.

## relay.proto 0.2.1

Phone to relay and link to relay, one WebSocket each. Two rules: the relay
keeps no queue (a frame to an offline peer is dropped with `PEER_OFFLINE`
and the link decides whether to `Notify`; the phone re-syncs from the link
on connect), and a push can wake a phone but never carries anything it can
act on. Whatever accounts a relay has are the app's and are not in this
file: what a device shows the relay is the token described next.

**Tokens.** `RelayHello.token` is what proves a device id belongs to the
device saying hello. Without it, anyone who learnt a phone's device id
could say hello as that phone and take its connection.

- **A phone makes its own.** On first run it generates 32 random bytes and
  sends them, as base64url without padding (43 characters), in every
  `RelayHello`. Nothing on the wire hands a phone a token, so none can be
  lost on the way.
- **The pairing claims the id.** The relay stores the hash of the token,
  the one shown in the hello of the connection the phone pairs on, when
  the pairing is committed and in the same write. Joining an offer claims
  nothing, and neither does saying hello: until its first pairing a device
  id has nothing to protect and the relay keeps nothing for it.
- **From then on the token is required.** A `RelayHello` for a claimed
  device id with another token, or none, is answered `UNAUTHORIZED` and
  the connection is closed. So is a phone's hello whose token is shorter
  than 43 characters or longer than 128, claimed or not.
- **The claim ends with the last pairing.** When a device's last pairing
  is removed the relay deletes the stored hash, and the id is unclaimed
  again.
- **The phone keeps its device id and its token together**, under the same
  protection, so it has both or neither. A phone that has its id but not
  its token cannot say hello as that id again, and makes a new device id.
- **The relay compares hashes in constant time and never logs a token.**

A link is different in one way: its token is made by the relay and comes
in `Paired`, on the pairing that claims its id, and it says hello with
none before that. The rest is the same, the claim ending with its last
pairing included: its next pairing brings a new `link_token`, and until
then the relay does not look at the one it still sends.

That difference leaves the link a known limit. If its connection is lost
after the relay commits its first pairing and before `Paired` arrives,
the relay requires a token the link never received, and the link is
refused with `UNAUTHORIZED`. `tether-link pair` is run by a person who
sees it fail, and the remedy is a new link identity (remove
`~/.config/tether-link/link.json`) and pairing again. It can only happen
on a pairing that claims the id, so there is no other phone to lose.

**A store the relay cannot read.** A relay that cannot read its store
does not know who is paired, so it says nothing about it. It answers a
`RelayHello` with `UNKNOWN` and closes the connection, or just closes it,
and never sends a `RelayHelloAck` whose `peers` it is not sure of. On a
connection already open it answers what it cannot check with `UNKNOWN`,
never `NOT_PAIRED`: that code is only for a relay that read its store and
found no pairing. A client for its part takes a connection that ended
before a `RelayHelloAck` as saying nothing about its pairings: it sets no
mark and clears none, and connects again, waiting as for `RATE_LIMITED`.

**Rate limits.** `RATE_LIMITED` answers a frame the relay did not act on
because the sender is over a limit of the relay's choosing. It carries
that frame's `id`. The frame is dropped, not kept for later. The
connection stays open, except in answer to a `RelayHello`, after which
the relay closes it. What the sender does depends on the frame:

- `RelayHello`: connect again, waiting 1 second the first time and twice
  as long each time after, up to 60 seconds, with some randomness added.
- `Envelope`: a packet of the session was lost, and Noise counts them, so
  the session is over, as after `PEER_OFFLINE`. The phone starts a new
  handshake, waiting as above if that is limited too. A relay therefore
  limits hellos, offers and pushes before it limits a session's envelopes.
- `Notify` and `LiveActivity`: that push is lost and is not sent again.
  The next one for the same run replaces it.
- `CreateOffer` and `JoinOffer`: the person is told to try again shortly.

**Versions.** A relay refuses a `RelayHello` whose `protocol_version` has
another first number than one it serves, or that it cannot read, with
`UNSUPPORTED_VERSION` and a `message` naming what it serves, and closes the
connection. It never refuses over the second or third number. Both clients
check `RelayHelloAck.protocol_version` the same way: on another first
number they disconnect and tell the person to update (`tether-link`, or the
app), and on anything else they carry on. A client from before the code
existed is shown the relay's `message`, which is why the message says it
all. See [Versions and tags](#versions-and-tags).

**Unpairing.** `Unpair` comes from either side and takes effect at the
relay at once: nothing more is routed between the two. If the other side
is connected the relay tells it, once, with a `peer` frame whose
`PeerState` has `unpaired` set and `online` false. A client from before
the field existed reads that as the peer going offline and ends the
session, which is the right half of it. Nothing is queued for a side that
is not connected, as nothing ever is: at its next `RelayHello` the device
is missing from `RelayHelloAck.peers`, and that is the signal that lasts.
An `Unpair` for a pairing that does not exist is answered `Empty`, as one
that does is, and sends nothing to anyone.
So a client treats three things as one, "this pairing is gone at the
relay":

- a `peer` frame with `unpaired` set;
- a device it holds as paired that is not in `RelayHelloAck.peers`;
- `NOT_PAIRED` in answer to an `Envelope` or a `Notify` for that device.

None of the three is authenticated by the other side: the relay says so
and that is all. So they may only take access away. The link ends the
device's session, reads nothing more from it and sends it no push, and
marks it unpaired in `tether-link devices`; it keeps the device's record
and its keys, and does not delete them. A relay that lies about this can
stop a phone reaching a link, which a relay can do anyway by not routing.

The mark is recoverable. It comes off when the relay lists the device as a
peer again: in `RelayHelloAck.peers`, or in a `peer` frame that does not
have `unpaired` set. The device is then let in as before, with a new
handshake. This gives the relay nothing, because the relay's word never
made a device trusted: the keys the link stored at pairing do, and every
session proves them end to end. A relay that says "unpaired" and then
"paired" has delayed a phone and no more. A mark that could not come off
would only turn a relay's passing fault into every phone having to pair
again. The one removal that lasts is the local one, `tether-link devices
revoke`, which deletes the record. The phone
does the same for a link: it shows that the computer no longer has this
phone paired, and offers to pair again.

**Sizes.** `Envelope.ciphertext` is at most **1,048,915 bytes**, in both
directions. That is the largest `Packet` a session makes. The session
layer reads no `Frame` over 1 MiB (1,048,576 bytes as protobuf), and a
frame of exactly that is cut into 16 pieces of 65,519 bytes and one of
272. Each piece gains its 16-byte tag, and each is one `transport` entry
with a one-byte field number and a length (three bytes for the 16 full
ones, two for the last): 16 x 65,539 + 291 = 1,048,915. A handshake
`Packet` is a few hundred bytes.

A relay enforces that number on `ciphertext` and nothing else about what
is inside, which it cannot read:

- An `Envelope` whose `ciphertext` is larger is passed on to nobody. The
  relay answers it with `UNKNOWN`, the frame's `id`, and a `message` that
  names the limit, and keeps the connection open. For the sender this is a
  packet that was lost, so the session it belonged to is over and the
  phone starts another.
- A relay need not read a WebSocket message that could not hold an
  allowed frame at all. One over 1,114,112 bytes (1 MiB and 64 KiB, which
  leaves room for the device ids around the largest `ciphertext`) it may
  refuse unread, closing the connection with WebSocket status 1009,
  "message too big". There is no frame `id` to answer at that point.

Neither side should ever meet either. The link does not send a `Frame`
over 1 MiB: a request whose answer would be larger is answered with an
`Error` instead, and the phone asks for less (a smaller `limit`, or a blob
in parts). A phone's frames are requests and are small. A sender that cuts
a frame into more and smaller pieces than it has to pays 18 bytes or so
for each and can go over the limit with a frame under 1 MiB; it is refused
the same, so cut in full pieces.

**Other refusals.** Asking for what the other kind of device asks for (a
link sending `JoinOffer`, a phone sending `CreateOffer` or `AcceptPair`)
is answered `UNKNOWN`. A `RelayHello` from a device id the relay knows as
the other `DeviceKind` is answered `UNAUTHORIZED`. Both are mistakes in a
client and not something a person is shown.

```protobuf
syntax = "proto3";

package tether.relay.v1;

// Phone <-> relay and link <-> relay, over one WebSocket each. The relay
// routes Envelopes between a paired phone and link, sends APNs pushes to a
// phone that is offline, and brokers pairing. It never sees a remote.Frame.
// Protocol version 0.2.1, also in RelayHello and RelayHelloAck. Only the
// first number is compared: the relay refuses a RelayHello of another one
// with UNSUPPORTED_VERSION, and a client leaves a relay whose RelayHelloAck
// shows another one.

message ClientFrame {
  uint64 id = 1;
  oneof kind {
    RelayHello hello = 2;
    CreateOffer create_offer = 3;     // link: start a pairing
    JoinOffer join_offer = 4;         // phone: scanned a QR
    AcceptPair accept_pair = 5;       // link: the typed code matched
    RegisterPush register_push = 6;   // phone
    Envelope envelope = 7;            // either: ciphertext for the peer
    Notify notify = 8;                // link: push to a phone that is offline
    LiveActivity live_activity = 9;   // link: plaintext allowlisted state
    Unpair unpair = 10;               // either
  }
}

message RelayFrame {
  uint64 id = 1;                      // echoes a ClientFrame id, or 0
  oneof kind {
    RelayError error = 2;
    RelayHelloAck hello_ack = 3;
    Offer offer = 4;
    PairStarted pair_started = 5;     // to both: the other side joined; run the Noise handshake over Envelopes
    Paired paired = 6;                // to both: routing is on
    Envelope envelope = 7;
    PeerState peer = 8;               // the paired peer went online or offline
    Empty empty = 9;
  }
}

message Empty {}

// RATE_LIMITED: the frame this answers was not acted on and is not kept.
// The connection stays open, except after a RelayHello. NOT_PAIRED is only
// said by a relay that read its store and found no pairing; one that could
// not read it answers UNKNOWN.
message RelayError {
  enum Code { UNKNOWN = 0; UNAUTHORIZED = 1; OFFER_EXPIRED = 2; NOT_PAIRED = 3; PEER_OFFLINE = 4; RATE_LIMITED = 5; UNSUPPORTED_VERSION = 6; }
  Code code = 1;
  string message = 2;                 // for UNSUPPORTED_VERSION, names the versions the relay serves
}

enum DeviceKind { DEVICE_KIND_UNKNOWN = 0; PHONE = 1; LINK = 2; }

// `token` is what proves a device id is this device's. A phone makes its
// own: 32 random bytes, as base64url without padding, the same in every
// RelayHello. The relay keeps its hash from the phone's first pairing and
// refuses any other token for that device id with UNAUTHORIZED. A link
// sends the link token from Paired, and nothing before its first pairing.
message RelayHello {
  string protocol_version = 1;
  DeviceKind kind = 2;
  string device_id = 3;
  string token = 4;
}

message RelayHelloAck {
  string protocol_version = 1;
  repeated PeerState peers = 2;       // every paired peer and whether it is online
}

message CreateOffer { string host_name = 1; }

message Offer {
  string offer_token = 1;             // goes into remote.PairOffer; single use, 10 minutes
  string relay_url = 2;
}

message JoinOffer { string offer_token = 1; }

message PairStarted { string peer_device_id = 1; }

message AcceptPair { string peer_device_id = 1; }   // the link, after the typed code matched

message Paired {
  string peer_device_id = 1;
  string link_token = 2;              // only to the link, only on its first pairing
}

message Unpair { string peer_device_id = 1; }

// As a `peer` frame: the paired peer went online or offline, or, with
// `unpaired`, the pairing is gone. That one is sent once, with `online`
// false, to the other side of an Unpair if it is connected, and is never in
// RelayHelloAck.peers. Nothing is kept for a peer that is not connected: it
// finds the device missing from `peers` at its next RelayHello. An Unpair
// for a pairing that does not exist is answered Empty and sends nothing.
message PeerState { string device_id = 1; bool online = 2; bool unpaired = 3; }

// Routed only between paired peers, and between the two sides of a pairing
// from PairStarted on. `ciphertext` is a remote.Packet. The relay drops it
// if the peer is offline and answers PEER_OFFLINE; the link then decides
// whether to Notify. `ciphertext` is at most 1048915 bytes, the largest
// Packet a session makes; the relay passes on nothing larger and answers
// UNKNOWN.
message Envelope {
  string to_device = 1;
  bytes ciphertext = 2;
  string from_device = 3;            // set by the relay on delivery to the sender's id; what a client puts here is ignored
}

message RegisterPush {
  string apns_token = 1;              // alert pushes, decrypted by the notification extension
  string apns_environment = 2;        // development | production
  string live_activity_push_token = 3;  // per activity, empty to clear
  bool live_activity_opt_in = 4;      // the phone's setting; the relay refuses LiveActivity when false
}

// A push to an offline phone. The relay builds the APNs request; the
// payload it carries is `sealed`, which only the phone can open.
message Notify {
  string to_device = 1;
  PushKind kind = 2;                  // the only plaintext: lets APNs set interruption level and collapse id
  string collapse_key = 3;            // run_id for RUN_STATE and BUDGET; run_id+seq for ASK
  bytes sealed = 4;                   // remote.SealedPush, HPKE to device_push_pubkey
}

enum PushKind { PUSH_KIND_UNKNOWN = 0; ASK = 1; RUN_STATE = 2; BUDGET = 3; WAKE = 4; }

// Plaintext by necessity: APNs hands this to the system, so the relay and
// Apple see it. The fields are the whole allowlist; adding one is a proto
// change reviewed as such. No names, titles, paths, commands or prompts.
// The phone maps run_ref to a run name locally.
message LiveActivity {
  string to_device = 1;
  string activity_token = 2;
  string run_ref = 3;                 // an opaque per-device alias, never the run_id
  uint32 state = 4;                   // remote.RunStateKind as a number
  uint32 steps = 5;
  int64 usd_used_micros = 6;
  int64 usd_limit_micros = 7;
  uint32 pending_asks = 8;
  uint32 secs_to_usd_cap = 9;
  bool ended = 10;
}
```

## Pairing

1. `tether-link pair` asks the relay for an `Offer` and prints a QR code
   holding `remote.PairOffer` (relay URL, the link's device id and Noise
   static public key, the offer token, the host name).
2. The phone scans it and sends `JoinOffer` to the relay, which tells both
   sides with `PairStarted` and routes between them from then on.
3. Phone and link run the Noise handshake (`Noise_XX_25519_ChaChaPoly_SHA256`)
   over `Envelope`s, as for a session. The payload of the phone's message 3
   is its `PairRequest` (its Noise static key, its signing key and
   algorithm, its push key, a name), so it arrives encrypted and bound to
   the handshake. The link refuses a request whose offer token is not the
   one it printed, whose device id is not the one the relay named, or whose
   static key is not the one the handshake proved. Both sides derive a
   six-digit code from the handshake hash.
4. The phone shows the code. The person types it into the terminal. The
   link compares; on a match it sends `AcceptPair` to the relay and
   `PairResult{accepted: true}` to the phone, and stores the device's three
   public keys in `~/.config/tether-link/devices.json` (0600). On a mismatch
   it sends `PairResult{accepted: false}` and ends the pairing. There is no
   yes/no prompt. `PairResult` travels as a `Push` (`Push.pair`, frame id
   0) over the transport the handshake made.
5. The relay replies `Paired` to both, with a `link_token` to the link on
   its first pairing; the link stores it and uses it in `RelayHello` from
   then on. In the same write as the pairing the relay stores the hash of
   the token the phone said hello with, if it holds none for that phone
   (see "Tokens" under [relay.proto](#relayproto-021)).

The QR code's text is `tether://pair#` followed by the `PairOffer`'s
protobuf bytes in base64url without padding. `tether-link pair` prints the
same text under the code, for a phone that cannot scan. An offer is good
for ten minutes and for one phone.

The code is the first four bytes of
SHA-256(`tether-remote-v1/code` followed by the handshake hash), read as a
big-endian number, modulo 1,000,000, shown as six digits with leading
zeros. For a handshake hash of 32 zero bytes it is `245083`.

`tether-link devices` lists paired devices; `tether-link devices revoke
<id>` removes one. A running `serve` reads `devices.json` again within a
second of the change, ends that device's session, and sends the relay
`Unpair`, which the relay passes on to the phone if it is connected (see
"Unpairing" under [relay.proto](#relayproto-021)). A device the relay
reports as unpaired is listed with `unpaired` and the time the link learnt
of it, until the relay lists it again.

`pair` and `serve` both hold the link's one connection to the relay, so
`pair` asks for `serve` to be stopped first.

## Push encryption

A notification is opened by the notification extension with no live
session and possibly days of offline, so the Noise transport cannot cover
it. Each push is a `remote.SealedPush` sealed with HPKE (RFC 9180): DHKEM
X25519, HKDF-SHA256, ChaCha20-Poly1305, base mode, to the device's push key
from `PairRequest.device_push_pubkey`. The `info` string is
`tether-remote-v1/push`; the AAD is one byte, the `PushKind`, so a payload
cannot be re-labelled. CryptoKit has HPKE natively; the extension decrypts
with the private key from the shared Keychain access group, which is why
the push key is a separate X25519 key and not the Secure Enclave key.

`Notify.sealed` is the 32-byte encapsulated key followed by the
ciphertext with its tag. `SealedPush.counter` starts at 1 and goes up by
one for each push to that device; the link keeps it in
`push-counters.json` beside `devices.json`, so it does not start again
when the link does.

The link sends an `ASK` push when an ask is raised and a `RUN_STATE` push
when a run halts or finishes, to each paired device that has no session
at that moment. A device in a session gets the `Push` frame instead.
`BUDGET` pushes and Live Activity updates are not sent yet.

The link uses the `hpke` crate. The relay sees `PushKind` and the collapse
key and nothing else. `proto/remote-session-vectors.json` has sealed pushes
and the private key that opens them.

## Live Activities

Allowed, opt-in per device, off by default. The `LiveActivity` message is
the whole allowlist of plaintext that ever leaves the link unencrypted: an
opaque run alias, a state number, a step count, spend and cap in micros,
pending ask count, seconds to cap, ended. No run id, no names, no titles,
no paths, no commands, no prompts. The app's setting defaults to off and
tells the person what the relay and Apple can see when they turn it on.

## tether-link

`crates/tether-link`, a binary. Modules in dependency order:

| Module | Does | Depends on |
| --- | --- | --- |
| `summarize` | `Vec<Event>` to `StepSummary` and `StepDetail`. Pure, no I/O | `tether-types`, `tether-trace` |
| `blast` | `ToolCall` to `BlastRadius` from `path` and `argv` and whether the sandbox can snapshot; `estimate = true` | `tether-types` |
| `signing` | `SignedBytes` for all seven kinds and verification, ECDSA P-256 (DER) and Ed25519, against `remote-vectors.json` | `p256`, `ed25519-dalek`, `sha2` |
| `daemon` | one client per project directory: `ListRuns`, `Events` with `from_seq`, `Answer`, `Halt`, `Resume`, `Steer`, `AmendBudget`, `Fork` with the operator token; backoff; offline reporting | `tonic`, the daemon's proto |
| `session` | Noise handshake and transport per paired device; nonce issue and replay cache; signature checks | `snow`, `signing` |
| `push` | HPKE seal of `SealedPush`; the per-device counter | `hpke` |
| `relay_client` | one outbound WebSocket, `relay.proto` in and out, one protobuf message per binary WebSocket message | `tokio-tungstenite`, `prost` |
| `store` | the link's own files: `link.json` (its id, Noise static key, relay and link token), `devices.json`, `push-counters.json`, all 0600 | `serde` |
| `asks` | the asks of a run and their state, read from its events | `tether-types` |
| `pair` | QR in the terminal, the typed code, `devices.json` | `qrcode` |
| `serve` | the loop: sessions, following runs, requests, pushes, reconnecting to the relay | all of the above |
| `main` | `tether-link serve`, `pair`, `devices` | `clap` |

How a step summary is derived:

- Step boundaries are the trace's `step` field; `first_seq` and `last_seq`
  fall out. Step 0, the run starting, is no turn and has no summary. A
  resumed run is summarized as it finally went: the stretch a resume
  abandoned is left out, so the step done again appears once.
- A budget amend is no step and no tool call. Its `tool.call` on the server
  `tether`, its decision and its result are left out of `kind`, `title`,
  `tool_calls`, `denied`, `detail` and the `ASKED` and `DENIED` markers,
  and out of `StepDetail.tools`; the step it landed in lists its events in
  `StepDetail.events`, the call as `tether.budget.amend` and the
  `budget.amend` with its field, limits and who made it. One made before
  the first turn has no step to be listed on. The step gets an `AMENDED`
  marker for each amend that was allowed, with the field, the limits and
  who made it as its note; an amend that was refused marks nothing.
- A steering note is no step and no tool call either, by the same rule:
  its `tool.call` on the server `tether` is left out of everything an amend
  is left out of. The step it landed in lists the call as `tether.steer`,
  the `steer.note` with who wrote it and what it says, and the `steer.read`
  with the ids the agent took.
- `kind`: no tool calls, `REASONING`; sandbox `read_file` or `list_dir`,
  `READ`; `write_file`, `EDIT`; `exec`, `RUN`; an external server's tool,
  `TOOL` unless its name matches `read_*`, `list_*`, `get_*` (read),
  `write_*`, `edit_*`, `create_*`, `delete_*` (edit), `exec*`, `run_*`,
  `bash` (run). The match is on the tool's own name without the server in
  front, ignores case, and takes the verb alone too, so an agent's `Write`
  is an edit and its `Bash` a run. Several kinds in one step: the heaviest
  wins (run over edit over `TOOL` over read) and the rest go in `also`. A
  `policy.ask` adds `ASK`; the step on which `run.state` became halted adds
  `HALT`. A step with nothing but the halt is `HALT` itself.
- `title`: for tools, the verb and the first path (`path` or `file_path`)
  or `argv[0]` plus one argument (`Edit src/main.rs`, `Run cargo test`); a
  `command` string is read by its first two words, and a path over 40
  characters is shown by its last two parts. For reasoning, the reply's
  first text line. Cut at 80 characters.
- `detail`: why the step was refused (`Denied: <reason>`) or halted
  (`Halted: <reason>`) if it was; otherwise, for a step with tool calls,
  the reply's first text line; otherwise empty.
- `denied`: the rules' denies on the step and each ask a person answered
  no.
- `cost_usd_micros`: this step's last `budget.tick` minus the previous
  step's; `cumulative` is the tick. Tokens likewise. `usd_per_minute_micros`
  is what the last five steps cost over the time they took.
- `markers`: `ASKED` and `DENIED` from policy events; `COST_SPIKE` when a
  step costs more than three times the mean of the steps before it;
  `CHECKPOINT` from `checkpoint` events; `AMENDED` from `budget.amend`
  events; `FORKED` on the first step a fork has of its own, and on no step
  of its parent, with `from <run> after step <n>` as its note; `DIVERGED`
  only on a replay with a recorded divergence, which the trace does not
  hold and the caller supplies. All `derived = true`.
- A fork's steps are numbered on from its parent's, so its first is not 1.
  Its opening events, in the step it keeps, are no turn; its costs count
  from the tick it opens with, so no step of the fork is charged with what
  the parent spent.
- `RunSummary.steerable`: the run was created `steerable`, the daemon holds
  it, its last state is running or suspended, and it has never been
  resumed, since a resumed run is carried on by Tether's loop, which reads
  no notes. A fork is never steerable. `RunSummary.forkable`: the run is
  not `model_only` and made no call to a tool of its agent's own, and a
  step of it is over (a checkpoint says so) or the run is. Both are for
  greying a control. The daemon decides, and says why when it refuses.
- `ToolCallView.args_blob`: the trace keeps a call's arguments in the event
  whatever their size, so over the inline cap this is the hash of their
  JSON, which the link serves from the event.

How a blast radius is derived, from the same reading of the call: `touches`
is its path and, for a run, the command's arguments that are not flags, at
most eight; `where` is `sandbox` or the server's name, outside the sandbox;
`reversible` is `YES` for a read, `VIA_SNAPSHOT` for an edit or a run in a
sandbox that can snapshot, `NO` for any other edit or run, and unknown for a
tool it cannot classify. A snapshot does not cover a tool outside the
sandbox.

What the link refuses to do, by construction: it has no request that edits
policy and no path from a phone message to a command line. An `AmendBudget`
changes one limit of one run and is itself put to that run's policy, as the
call `tether.budget.amend`; a `Fork` carries no policy and the fork is held
to its parent's; a `Launch` names a table in the project's file.

## v0.8 "it steers"

What a phone can do to a run beyond answering it and halting it. Designed
2026-12-05 and shipped in v0.8.0 on 2026-12-27; decisions 25 to 29 below
settle what the designs left open. `remote.proto` 0.3.0 is the
phone's side of all of it, 0.4.0 adds the list of what a project can
launch, and 0.5.0, in v0.9, lets a fork be the agent's program run again.

| Request | The daemon's RPC | Goes through policy as | Recorded as | Answer |
| --- | --- | --- | --- | --- |
| `Steer` | `Steer` | `tether.steer` `{text}` | `steer.note`, then `steer.read` when the agent takes it | `SteerResult` |
| `AmendBudget` | `AmendBudget` | `tether.budget.amend` `{field, to}` | `budget.amend` | `AmendResult` |
| `Fork` | `Fork` | the note, as `tether.steer` on the fork | a new run whose `run.created` has `parent`, and a `steer.note` on it | `RunSummary` (`forked`) |
| `Fork` with `rerun` | `Fork` with `rerun` | `tether.launch` `{name}`, then the note as `tether.steer`, both by the fork's policy | a new run whose `run.created` has `parent` with `mode: "rerun"` and `launched_from` | `RunSummary` (`forked`, with `rerun`) |
| `Launch` | `Launch` | `tether.launch` `{name}`, by the new run's own policy | a new run whose `run.created` has `launched_from` | `RunSummary` (`launched`) |

Each is signed by the device, checked by the link as a `Halt` is, and
passed to the daemon with the operator credential, the device's id, the
signature and the algorithm. The daemon records those three on the event,
so the trace says which device did it: `by` is `link:<device_id>`. With no
rule a `tether.*` call is allowed, since it comes from the operator
credential and never from the agent; a project that wants no notes or no
amends from phones writes `deny` for it. A rule that says `ask` refuses,
with a reason that starts `ask_unsupported`: nobody can be asked about what
a person is already doing by hand.

- **Steering note**: a channel, never injection. The run holds a note
  until its agent asks; the SDK exposes `run.steer()`, which returns the
  notes not yet handed over and records a `steer.read`; the agent's loop
  decides where they go. A run takes notes only if its agent created it
  `steerable`, so `--endpoint` runs, forks and runs carried on after a
  resume cannot be steered: `RunSummary.steerable` is false and the app
  greys the control. A `Steer` sent anyway is `FAILED_PRECONDITION`.
- **Budget amend**: the engine takes the latest amend of a field as its
  limit, and replay reads amends from the trace. `to` is a whole number,
  millionths of a dollar for `max_usd`. A limit lowered below what is
  used halts the run at its next call, which is a way to stop a run at a
  step boundary and say why. An amend is for a run that is going.
- **Fork**: a new run from the end of `step`, with the parent's events up
  to there by reference and its budget counters carried on (decision 26).
  The parent is only read. The fork is carried on by Tether's plain loop
  and not by the agent's program, so it is not `steerable`, and a run whose
  agent ran its own tools is not `forkable` (decision 7). A fork from a
  phone has no policy of its own and always has a note (decision 28).
- **Fork with the program run again** (0.5.0, v0.9): `Fork.rerun`. The
  daemon starts the program of the `[[agent]]` table the parent was
  launched from, as a launch does, answers it from the parent's trace to
  the end of `step`, and it asks live from the step after. The link names
  the project's own `tether.toml` as where the table is; a phone names no
  file. `Fork.task` is the task the parent was launched with, given again:
  the parent's trace has its SHA-256 and not its text, the daemon checks
  the one against the other, and a task that differs is
  `FAILED_PRECONDITION`. It travels inside the session, so the relay never
  sees it, and it is in what the device signs (decision 31). The fork's
  `run.created` has a `launched_from` of its own with the device and its
  signature, and the launch goes through the fork's policy as
  `tether.launch` before the program is started. A note is for the agent,
  which reads it at the step after, and may be left out; one for a run
  that was not steerable is `FAILED_PRECONDITION`. `RunSummary.rerunnable`
  says which runs take it: launched, the table still in the file, and
  nothing refusing a rerun of the trace, which a `model_only` run and one
  whose agent ran its own tools do. A request for any other run is
  `FAILED_PRECONDITION` and says which of those it is. `RunSummary.rerun`
  is set on the fork, whose `parent_run_id` and `parent_step` say what it
  was answered from, and its first live step carries the `FORKED` marker.
  A fork that left its parent's trace before `step` was never forked: it
  is `HALTED` with a `state_reason` that starts `diverged`, and has no
  marker.
- **Decision markers**: derived only, in the link. No `ext.*` writer.
  `AMENDED` and `FORKED` are the two this phase added.
- **Launch**: `[[agent]]` tables in the project's `tether.toml` (`name`,
  `command`, `args`, `cwd`, `policy`, `provider`, `script`,
  `reports_tools`, `steerable`; the
  [policy reference](policy-reference.md#agent) has each).
  `HelloAck.projects[].agents` lists them, by name and command line, read
  from the file when the phone says hello. `Launch(project_id, name, task)`
  has the daemon make a run held to the table's policy, put the launch to
  that policy, and start the table's program with `task` in `TETHER_TASK`.
  The command line is fixed in the file; nothing from the phone is spliced
  into it, and the task is in no argument and no event: `launched_from`
  has its SHA-256, with the device that signed the launch (decision 9,
  decision 29). The answer is the new run's summary, and the link follows
  the run from then on, so a `Tail` of it works at once. A launch its
  policy refused is a run that is `FINISHED` with a `state_reason` that
  starts `launch refused`, and nothing was started. A name the file does
  not have, a file that does not parse and a program that cannot be
  started are `FAILED_PRECONDITION` with the daemon's words, as is a task
  over 32768 bytes; a project id
  this link does not serve is `NOT_FOUND`; a daemon from before 0.8 is
  `UNSUPPORTED`. The link starts no daemon, so a project with none up
  answers `DAEMON_OFFLINE`: for launches to work when nothing is
  running, keep the project's daemon up with `--idle-secs 0`.

## Decisions

| # | Decision | Outcome | Date |
| --- | --- | --- | --- |
| 1 | Which runs the phone covers | Daemon runs only: SDKs and `tether run -- <command>`. Not `--script` | 2026-12-05 |
| 2 | One link, many project directories | Yes; `RunSummary.project_id` groups runs. No per-user daemon | 2026-12-05 |
| 3 | Proto shape | Frames on a relayed stream, not a gRPC `service` | 2026-12-05 |
| 4 | Proto versioning | Own tag series `remote-proto/vX.Y.Z`; `relay.proto` rides the same tag; `remote-proto/v0.2.0` is tagged as soon as PR 3 merges, since `tether-apps` pins a submodule to it | 2026-12-05 |
| 5 | Signing | ECDSA P-256 SHA-256 from the Secure Enclave, DER; Ed25519 kept for other platforms; `SigningAlg` in `PairRequest`; exact bytes above; shared vectors | 2026-12-05 |
| 6 | Derived things | `BlastRadius` and `Marker` are hints, labelled `estimate` and `derived`; the app never shows them as the reason a call is safe | 2026-12-05 |
| 7 | Fork of `model_only` runs | Disabled in the first version | 2026-12-05 |
| 8 | Steering | SDK channel, never injection; `--endpoint` runs unsteerable | 2026-12-05 |
| 9 | Launch input | `TETHER_TASK` in the program's environment | 2026-12-05 |
| 10 | Pairing confirmation | The phone shows a six-digit code; the person types it into the terminal; no yes/no | 2026-12-05 |
| 11 | Operator credential | A file the daemon writes, `<dir>/operator.token`, 0600. A key-based version may replace it later without a proto change | 2026-12-05 |
| 12 | Live Activities | Allowed, opt-in per device, off by default, the `LiveActivity` message as the whole plaintext allowlist; the app maps `run_ref` to a name locally | 2026-12-05 |
| 13 | Relay storage | No queue. Offline peer: `PEER_OFFLINE`, the link decides whether to push, the phone re-syncs from the link | 2026-12-05 |
| 14 | Push key | X25519 in the shared Keychain group, separate from the Noise static key, so the notification extension can decrypt | 2026-12-05 |
| 15 | Resume with an inline answer | One call: `Resume.answer` answers the pending ask, then the run resumes | 2026-12-05 |
| 16 | What PR 5 is built against | The loopback relay stub in `crates/tether-link/tests/relay_stub.rs`; the hosted relay comes with the app | 2026-12-06 |
| 17 | Framing on the relay | `remote.Packet` in `Envelope.ciphertext`: one handshake message, or the transport messages of one `Frame`; a new handshake per session, started by the phone | 2026-12-06 |
| 18 | Who an envelope is from | The relay stamps `Envelope.from_device` on delivery; the link trusts it only to pick the stored key the handshake must then prove | 2026-12-06 |
| 19 | Where `PairRequest` and `PairResult` travel | `PairRequest` is the payload of handshake message 3; `PairResult` is a `Push` | 2026-12-06 |
| 20 | Unknown enum values and fields | Never hide data, never widen an action: runs and steps with unknown kinds are shown generically, asks with an unknown status are shown read-only, hints are dropped, errors fall back to the message text, unknown pushes show a generic notification. Tested by forward-compat entries in the session vectors | 2026-12-09 |
| 21 | Telling the other side of an `Unpair` | `PeerState.unpaired`, sent once to a connected peer; nothing queued; a device missing from `RelayHelloAck.peers` is the durable signal and `NOT_PAIRED` on an `Envelope` or `Notify` means the same. Unauthenticated, so it only takes access away: the link marks the device unpaired and keeps its record and keys. The mark is recoverable: it clears when the relay lists the device as a peer again, since trust comes from the stored keys and the authenticated session and never from the relay's word; only a local `tether-link devices revoke` is permanent. Not a new frame (an older client would ignore it whole) and not a close code (one connection carries several pairings) | 2026-12-10 |
| 22 | Relay protocol version | Compatibility is by the first number only, as for `Hello`; a break is a new package. The relay refuses another first number with `UNSUPPORTED_VERSION`, and the message names what it serves; clients check `RelayHelloAck.protocol_version` and on another first number disconnect and say to update. Numbering of the files and of the `remote-proto` tag is in "Versions and tags" | 2026-12-10 |
| 23 | How a phone proves its device id to the relay | A secret the phone makes itself and sends in `RelayHello.token`; the relay stores its hash in the same write as the phone's first pairing, requires it from then on, and deletes it with the device's last pairing. No new field. Not a token in `Paired` as the link has, because one lost between the commit and its arrival locks the device id out, which the link accepts as a known limit; not a signed challenge, which costs fields, a round trip and a key that works in the background, to keep a hash out of the relay's store | 2026-12-12 |
| 24 | `RATE_LIMITED` and an unreadable store | `RATE_LIMITED`: the frame is dropped, the connection stays open except after a hello, and a limited `Envelope` ends the session as `PEER_OFFLINE` does. No retry-after field: clients wait 1 s doubling to 60 s. A relay that cannot read its store answers `UNKNOWN` and never `NOT_PAIRED`, and sends no `RelayHelloAck` | 2026-12-12 |
| 25 | How a steering note is recorded | Two event types, as every pair in the trace is two: `steer.note` when a note is posted (`id`, `text`, `by` and the signed fields), after the `tool.call` on the server `tether` that put it to policy as `tether.steer`, and `steer.read` when the agent takes its notes (`ids`, oldest first; never written empty). The notes waiting for an agent are every `steer.note` whose id no `steer.read` names, across the whole trace; the run rebuilds them from that on a resume and replay gives `run.steer()` the same notes at the same request. A run takes notes only when its agent created it `steerable` (`run.created.data.steerable`); `TakeSteers` takes the run's token and `Steer` the operator credential | 2026-12-22 |
| 26 | What a fork is | `tether resume` at a seq the person chooses, under a new run id: the parent's events to that seq by reference (`run.created.data.parent`, with the parent's chain hash at the seq so `verify` can check it), then Tether's plain loop over the model and the sandbox tools, with the workspace rebuilt as `--live-after-divergence` rebuilds it. `pack` of a child includes the parent's prefix. The plain loop is not the agent, so a fork cannot be steered; a `--note` is recorded on the child and shown, not delivered. Re-running the agent's program against the recording, which would change this, is a later design | 2026-12-21 |
| 27 | Order and the first cut | `budget.amend`, steer, fork, the proto, launch, docs. Launch is the first cut if the phase runs long; the demo does not use it | 2026-12-21 |
| 28 | What a phone's `Fork`, `AmendBudget` and `Launch` carry | `Fork` has no policy field: the daemon's RPC takes a policy file's text, and a phone that could send one would be a phone that edits policy, which the link has no request for; a fork under other limits is `tether fork --policy` at the terminal, or a `Fork` and then an `AmendBudget` on it. `Fork.note` is required from a phone, because the note is the one event of a fork that records who made it and a fork with no device on it would break "the trace says which device". `AmendBudget.to` is an `int64`, millionths of a dollar for `max_usd`, so that what is signed is never a float. The four are answered by outcome: policy saying no is a result (`SteerResult.posted`, `AmendResult.amended` false, with the rule and the reason), a run that cannot take the request is the new `FAILED_PRECONDITION` with the daemon's words, and only a failed check of who is asking is `UNAUTHORIZED`. `Launch` before the link serves it is `UNSUPPORTED`, the code that already means "this link cannot do that", and not a code added to be taken away | 2026-12-26 |
| 29 | How a launch is built | The daemon makes the run and the program does not: the launch has to be put to the run's policy before anything is started, `run.created` has to say what the run was launched from, and the phone has to be told which run it started, so `Launch` is `tether run --endpoint` with the table's flags and not plain `tether run -- <command>`. The program is given the run it was launched for; a program written with an SDK takes it with the `Attach` RPC, which the SDKs call when they find `TETHER_ATTACH`, and makes no second run. With no rule `tether.launch` is allowed, like every call on `tether`: it comes from the operator credential, and writing the `[[agent]]` table is the opt-in. A rule that says `ask` refuses it. A refused launch is a finished run that says so, and the answer to the phone is that run's summary either way (`launched`), so 0.3.0's arm is kept and no result message is added. The table has three keys beyond the six first written down: `script` for the `fake` provider, `reports_tools` and `steerable`, which are what `tether run` takes as flags or an SDK program says for itself. `launched_from` records who launched it, with the device and its signature, beside the table's name and the task's hash. The program is given no provider key the daemon holds. The link starts no daemon: a project whose daemon is down answers `DAEMON_OFFLINE`. `Project.agents` is a field added to the wire, so the file is 0.4.0 by the rule in [Versions and tags](#versions-and-tags) | 2026-12-27 |
| 30 | A rerun fork from the phone | `Fork.rerun` and `Fork.task`, `remote.proto` 0.5.0, in v0.9. Served only for a run with `launched_from` whose `[[agent]]` table still exists and whose tools Tether ran; the task is checked against the recorded hash and never seen by the relay. How it is signed is decision 31. A plain `Fork` is unchanged | 2026-12-27 |
| 31 | How a rerun fork is signed | As a kind of its own, `fork_rerun`: `run_id`, `step`, `note`, `task`, `device_id`, `issued_at_unix`, `nonce`. Decision 30 first said the signed bytes need not change because `SignedBytes("fork", ...)` covered the whole message. It does not: it is a list of six fields, so `rerun` and `task` would have been outside the signature, a plain fork's signature would have held for a request that starts a program, and a link from before 0.5 would have made a plain fork of a rerun. With its own kind none of the three is so. `fork` is byte for byte what it was, and its vectors did not change. A rerun's note may be empty: the device is recorded in the fork's `launched_from`, and the note is for the agent | 2026-12-28 |
