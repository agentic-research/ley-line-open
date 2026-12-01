// Daemon protocol drift gate, Go half (bead ley-line-open-b5a77b / A-1).
//
// THIS gate (Go side, no daemon round-trip): strict-unmarshals each
// fixture's `response` payload from `rs/ll-open/cli-lib/tests/fixtures/
// daemon-protocol.json` into the matching typed Go binding declared by
// `daemon.capnp`. Pins FIXTURE ↔ SCHEMA agreement.
//
// The companion Rust gate at
// rs/ll-open/cli-lib/tests/integration.rs::daemon_protocol_gate_* DOES
// spawn the daemon and validates HANDLER ↔ FIXTURE agreement at runtime.
//
// Composing the two:
//   handler ↔ fixture (Rust gate) + fixture ↔ schema (this gate)
//   ⇒ handler ↔ schema (transitively)
//
// Either half failing means the chain broke. Together they extend T8.10's
// cross-runtime fixture pattern (bead 6b7d43) from the substrate (capnp
// segment files; see binding/binding_test.go) to the daemon protocol
// (JSON wire).
//
// Fixtures with non-null `go_drift_skip` are skipped here with the drift
// reason as the skip message — the Rust runtime gate still runs for them.
// The skip count is the diagnostic for A-2 (bead b631c8) to track schema
// reconciliation progress: every skip removed is one op whose fixture
// shape matches the typed Go binding.

package daemon_test

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"testing"

	"github.com/agentic-research/ley-line-open/clients/go/leyline-schema/daemon"
	"github.com/agentic-research/ley-line-open/clients/go/leyline-schema/daemon/wire"
)

// fixturePath joins the repo-root-relative path to the daemon protocol
// fixture file. Same un-vendored layout as binding/binding_test.go — one
// source of truth, both runtimes assert against it.
func fixturePath() string {
	return filepath.Join(
		"..", "..", "..", "..",
		"rs", "ll-open", "cli-lib", "tests", "fixtures",
		"daemon-protocol.json",
	)
}

// fixtureEntry is the shape of each per-op entry in daemon-protocol.json.
// Fields not used by this test (like response_required_keys, used only by
// the Rust side) are decoded as raw json.RawMessage to keep the gate
// resilient to future fixture-schema additions.
type fixtureEntry struct {
	Request              json.RawMessage `json:"request"`
	Response             json.RawMessage `json:"response"`
	ResponseRequiredKeys json.RawMessage `json:"response_required_keys"`
	ResponseOptionalKeys json.RawMessage `json:"response_optional_keys"`
	GoBinding            *string         `json:"go_binding"`
	GoDriftSkip          *string         `json:"go_drift_skip"`
}

func loadFixtures(t *testing.T) map[string]fixtureEntry {
	t.Helper()
	// `data`, not `bytes` — the `bytes` package is imported for
	// bytes.NewReader and shadowing it makes the file harder to scan.
	data, err := os.ReadFile(fixturePath())
	if err != nil {
		t.Fatalf("read daemon-protocol.json: %v", err)
	}
	// Decode permissively so the top-level `_doc` string is ignored.
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(data, &raw); err != nil {
		t.Fatalf("parse daemon-protocol.json: %v", err)
	}
	out := make(map[string]fixtureEntry, len(raw))
	for op, payload := range raw {
		if op == "_doc" {
			continue
		}
		var entry fixtureEntry
		if err := json.Unmarshal(payload, &entry); err != nil {
			t.Fatalf("parse fixture %q: %v", op, err)
		}
		out[op] = entry
	}
	return out
}

// Hand-written Go struct mirrors of `daemon.capnp` types, with explicit
// JSON tags that map schema field names (camelCase per capnp convention)
// to the snake_case wire format LLO's handlers emit. The mapping is the
// "JSON-as-carrier" pattern from cloister `interlace-spec/0.1.0/README.md`:
// the typed contract is the schema; the carrier-format naming is a
// per-implementation tag.
//
// These mirror exactly the fields declared in
// rs/ll-core/public-schema/capnp/daemon.capnp. When a new field is added
// to the schema (additively per ADR-0014 §2), add it here too with a
// matching `json:"snake_case"` tag.
//
// A future bead (mache-a5ad09 follow-up) may promote these into a shipped
// `clients/go/leyline-schema/daemon/types.go` so mache (and other Go
// consumers) can import them directly. For now they live in the test
// file alongside the drift gate that validates them.

// All UInt64/Int64 fields carry `,string` because the capnp-json codec
// (C++ JsonCodec compatible, adopted in b0ea2e) encodes 64-bit ints as
// JSON strings to avoid JS Number precision loss. Go's json.Unmarshal
// needs the `,string` tag to accept `"123"` into `*uint64` / `*int64`.

type passStatus struct {
	LastRunAtMs *int64  `json:"last_run_at_ms,string"`
	Basis       *uint64 `json:"basis,string"`
	Error       *string `json:"error,omitempty"`
}

type enrichmentEntry struct {
	Name   *string     `json:"name"`
	Status *passStatus `json:"status"`
}

type statusResponse struct {
	OK          *bool   `json:"ok"`
	Generation  *uint64 `json:"generation,string"`
	ArenaPath   *string `json:"arena_path"`
	ArenaSize   *uint64 `json:"arena_size,string"`
	Phase       *string `json:"phase"`
	CurrentRoot *string `json:"current_root,omitempty"`
	// b0ea2e reshape: legacy `enrichment :Text` (JSON-encoded string)
	// is no longer emitted by the daemon — the typed shape rides in
	// `enrichment_typed` below. Field kept here as `omitempty` for
	// back-compat with consumers that pinned the v0.2.x bindings.
	Enrichment      *string           `json:"enrichment,omitempty"`
	EnrichmentTyped []enrichmentEntry `json:"enrichment_typed"`
	HeadSHA         *string           `json:"head_sha,omitempty"`
	LastReparseAtMs *int64            `json:"last_reparse_at_ms,string"`
	Error           *string           `json:"error,omitempty"`
	// Bead ley-line-open-246526: the canonical --source directory.
	SourceRoot *string `json:"source_root,omitempty"`
	StoreRoot  *string `json:"store_root,omitempty"`
	// Bead ley-line-open-80f037: whether a root has been published;
	// current_root is present exactly when it is true.
	RootPublished *bool `json:"root_published"`
}

type snapshotResponse struct {
	OK            *bool   `json:"ok"`
	Generation    *uint64 `json:"generation,string"`
	CurrentRoot   *string `json:"current_root,omitempty"`
	RootPublished *bool   `json:"root_published"`
}

type node struct {
	ID       *string `json:"id"`
	ParentID *string `json:"parent_id"`
	Name     *string `json:"name"`
	Kind     *int32  `json:"kind"`
	Size     *int64  `json:"size,string"`
	// Record is omitted by list_children (directory listings stay small;
	// see Copilot review on PR #8). get_node / read_content emit it
	// when the SQL `record` column is non-null. `omitempty` here is
	// load-bearing for json.Marshal round-trips in this test.
	Record *string `json:"record,omitempty"`
}

type ref struct {
	NodeID   *string `json:"node_id"`
	SourceID *string `json:"source_id"`
}

type readContentResponse struct {
	OK      *bool   `json:"ok"`
	Content *string `json:"content,omitempty"`
	Error   *string `json:"error,omitempty"`
}

type readSourceResponse struct {
	OK        *bool   `json:"ok"`
	Content   *string `json:"content,omitempty"`
	BlobHash  *string `json:"blob_hash,omitempty"`
	StoreRoot *string `json:"store_root,omitempty"`
	// The entry's git mode, six octal digits (ADR-0045).
	Mode  *string `json:"mode,omitempty"`
	Error *string `json:"error,omitempty"`
}

type pathHash struct {
	Path     string `json:"path"`
	BlobHash string `json:"blob_hash"`
}

// lineRange mirrors LineRange: base lines, 0-based, half-open.
type lineRange struct {
	Start uint32 `json:"start"`
	End   uint32 `json:"end"`
}

type staleRefusal struct {
	Path      string      `json:"path"`
	Expected  string      `json:"expected"`
	Current   string      `json:"current"`
	Conflicts []lineRange `json:"conflicts,omitempty"`
}

// proposalRefusal mirrors ProposalRefusal. `reason` is a RefusalReason
// enumerant in its snake_case wire spelling.
type proposalRefusal struct {
	Reason *string        `json:"reason"`
	Path   *string        `json:"path,omitempty"`
	Moved  []staleRefusal `json:"moved,omitempty"`
	Other  *string        `json:"other,omitempty"`
}

type proposeResponse struct {
	OK              *bool            `json:"ok"`
	StoreRoot       *string          `json:"store_root,omitempty"`
	Blobs           []pathHash       `json:"blobs,omitempty"`
	Merged          []string         `json:"merged,omitempty"`
	Refusal         *proposalRefusal `json:"refusal,omitempty"`
	Error           *string          `json:"error,omitempty"`
	PostCommitError *string          `json:"post_commit_error,omitempty"`
}

type listChildrenResponse struct {
	OK       *bool  `json:"ok"`
	Children []node `json:"children"`
}

type getNodeResponse struct {
	OK    *bool   `json:"ok"`
	Node  *node   `json:"node,omitempty"`
	Error *string `json:"error,omitempty"`
}

type findCallersResponse struct {
	OK      *bool `json:"ok"`
	Callers []ref `json:"callers"`
}

type findDefsResponse struct {
	OK   *bool `json:"ok"`
	Defs []ref `json:"defs"`
}

type findCalleesResponse struct {
	OK      *bool `json:"ok"`
	Callees []ref `json:"callees"`
}

type getDbPathResponse struct {
	OK           *bool   `json:"ok"`
	DBPath       *string `json:"db_path"`
	CtrlPath     *string `json:"ctrl_path"`
	BindingsPath *string `json:"bindings_path"`
	ASTPath      *string `json:"ast_path"`
	SourcePath   *string `json:"source_path"`
	HeadPath     *string `json:"head_path"`
}

type queryRefusal struct {
	Reason  *string `json:"reason"`
	Action  *string `json:"action"`
	Subject *string `json:"subject,omitempty"`
}

type queryTruncation struct {
	Limit *uint32 `json:"limit"`
}

type queryResponse struct {
	OK         *bool              `json:"ok"`
	Columns    []string           `json:"columns"`
	Rows       [][]wire.QueryCell `json:"rows"`
	Error      *string            `json:"error,omitempty"`
	Refusal    *queryRefusal      `json:"refusal,omitempty"`
	Truncation *queryTruncation   `json:"truncation,omitempty"`
}

// ── Sheaf ops (ae7a35) ─────────────────────────────────────────────

type sheafSetTopologyResponse struct {
	OK            *bool   `json:"ok"`
	Regions       *uint32 `json:"regions"`
	Restrictions  *uint32 `json:"restrictions"`
	DeltaZeroMode *bool   `json:"delta_zero_mode"`
}

type sheafInvalidateResponse struct {
	Invalidated     []uint32 `json:"invalidated"`
	Count           *uint32  `json:"count"`
	Generation      *uint64  `json:"generation,string"`
	PriorGeneration *uint64  `json:"prior_generation,string"`
}

type sheafDefectResponse struct {
	Defect     *float64 `json:"defect"`
	Generation *uint64  `json:"generation,string"`
	Valid      *uint32  `json:"valid"`
	Total      *uint32  `json:"total"`
}

type sheafStatusResponse struct {
	Generation   *uint64  `json:"generation,string"`
	Valid        *uint32  `json:"valid"`
	Total        *uint32  `json:"total"`
	Defect       *float64 `json:"defect"`
	TrackedEdges *uint32  `json:"tracked_edges"`
}

type sheafLearnedWeight struct {
	A            *uint32  `json:"a"`
	B            *uint32  `json:"b"`
	CoChangeRate *float64 `json:"co_change_rate"`
	Observations *uint64  `json:"observations,string"`
}

type sheafLearnedWeightsResponse struct {
	OK        *bool                `json:"ok"`
	Weights   []sheafLearnedWeight `json:"weights"`
	EdgeCount *uint32              `json:"edge_count"`
}

// decoderFor returns a function that attempts to unmarshal a response into
// the typed binding named by go_binding. Returns nil if the name is
// unknown — the gate treats unknown names as a fixture authoring error.
func decoderFor(name string) func([]byte) error {
	switch name {
	// The shipped daemon/wire types decode the same fixtures strictly, so a
	// field the daemon emits that wire lacks fails here (bead
	// ley-line-open-247489).
	case "StatusResponse":
		return func(b []byte) error {
			var v statusResponse
			if err := strictUnmarshal(b, &v); err != nil {
				return err
			}
			var w wire.StatusResponse
			return strictUnmarshal(b, &w)
		}
	case "SnapshotResponse":
		return func(b []byte) error { var v snapshotResponse; return strictUnmarshal(b, &v) }
	case "ReadContentResponse":
		return func(b []byte) error { var v readContentResponse; return strictUnmarshal(b, &v) }
	case "ReadSourceResponse":
		return func(b []byte) error {
			var v readSourceResponse
			if err := strictUnmarshal(b, &v); err != nil {
				return err
			}
			var w wire.ReadSourceResponse
			return strictUnmarshal(b, &w)
		}
	case "ProposeResponse":
		return func(b []byte) error {
			var v proposeResponse
			if err := strictUnmarshal(b, &v); err != nil {
				return err
			}
			var w wire.ProposeResponse
			return strictUnmarshal(b, &w)
		}
	case "ListChildrenResponse":
		return func(b []byte) error { var v listChildrenResponse; return strictUnmarshal(b, &v) }
	case "GetNodeResponse":
		return func(b []byte) error { var v getNodeResponse; return strictUnmarshal(b, &v) }
	case "FindCallersResponse":
		return func(b []byte) error { var v findCallersResponse; return strictUnmarshal(b, &v) }
	case "FindDefsResponse":
		return func(b []byte) error { var v findDefsResponse; return strictUnmarshal(b, &v) }
	case "FindCalleesResponse":
		return func(b []byte) error { var v findCalleesResponse; return strictUnmarshal(b, &v) }
	case "GetDbPathResponse":
		return func(b []byte) error { var v getDbPathResponse; return strictUnmarshal(b, &v) }
	case "QueryResponse":
		return func(b []byte) error {
			var v queryResponse
			if err := strictUnmarshal(b, &v); err != nil {
				return err
			}
			var w wire.QueryResponse
			return strictUnmarshal(b, &w)
		}
	case "ExecutionErrorResponse":
		// LLO bead ley-line-open-e347ae: the classification decodes
		// strictly, and its code is a name of the generated
		// ExecutionErrorCode enum, the mirror of execution.capnp's ErrorCode.
		return func(b []byte) error {
			var w wire.ExecutionErrorResponse
			if err := strictUnmarshal(b, &w); err != nil {
				return err
			}
			if w.ExecutionError == nil || w.ExecutionError.Code == nil || w.ExecutionError.Retryable == nil {
				return fmt.Errorf("executionError lacks code or retryable: %s", b)
			}
			code := daemon.ExecutionErrorCodeFromString(*w.ExecutionError.Code)
			if code.String() != *w.ExecutionError.Code {
				return fmt.Errorf("executionError code %q is not an ExecutionErrorCode", *w.ExecutionError.Code)
			}
			return nil
		}
	case "SheafSetTopologyResponse":
		return func(b []byte) error { var v sheafSetTopologyResponse; return strictUnmarshal(b, &v) }
	case "SheafInvalidateResponse":
		return func(b []byte) error { var v sheafInvalidateResponse; return strictUnmarshal(b, &v) }
	case "SheafDefectResponse":
		return func(b []byte) error { var v sheafDefectResponse; return strictUnmarshal(b, &v) }
	case "SheafStatusResponse":
		return func(b []byte) error { var v sheafStatusResponse; return strictUnmarshal(b, &v) }
	case "SheafLearnedWeightsResponse":
		return func(b []byte) error { var v sheafLearnedWeightsResponse; return strictUnmarshal(b, &v) }
	default:
		return nil
	}
}

// strictUnmarshal fails on unknown fields AND on trailing non-whitespace.
// The drift gate's job is to catch any divergence: schema declaring a field
// the handler doesn't emit, handler emitting a field the schema doesn't
// declare, OR a fixture accidentally containing multiple JSON values.
// Without DisallowUnknownFields + the explicit EOF check, json.Decode would
// silently drop unknown fields and ignore trailing junk.
func strictUnmarshal(data []byte, v any) error {
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	if err := dec.Decode(v); err != nil {
		return err
	}
	// Refuse to silently accept trailing content. A second Token() call
	// must return io.EOF; anything else means the fixture contained extra
	// data the first Decode didn't consume.
	if _, err := dec.Token(); err != io.EOF {
		if err == nil {
			return fmt.Errorf("trailing content after first JSON value")
		}
		return fmt.Errorf("trailing content: %v", err)
	}
	return nil
}

// TestDaemonProtocolGate_FixturesDecodeIntoTypedBindings pins the
// FIXTURE ↔ SCHEMA half of the drift chain. For every op fixture whose
// `go_drift_skip` is null, attempt a strict-decode of the fixture's
// `response` JSON payload (NOT a live daemon response — this test never
// talks to the daemon; the Rust gate handles runtime handler validation)
// into the matching hand-written Go binding that mirrors `daemon.capnp`.
//
// A decode failure here means the FIXTURE shape disagrees with the
// schema-mirroring Go binding. Fix the schema (A-2, bead b631c8) — and
// the fixture entry's response payload — to reconcile. The Rust gate
// then catches any HANDLER ↔ FIXTURE drift at runtime, completing the
// handler ↔ schema chain transitively.
//
// Fixtures with non-null `go_drift_skip` are skipped with the drift
// reason as the diagnostic message. As A-2 reconciles schema fields,
// each `go_drift_skip` flips to null and the matching op starts running
// here. The count of skipped ops is the visible progress metric for A-2.
func TestDaemonProtocolGate_FixturesDecodeIntoTypedBindings(t *testing.T) {
	fixtures := loadFixtures(t)
	if len(fixtures) == 0 {
		t.Fatal("expected at least one op fixture")
	}

	for op, entry := range fixtures {
		t.Run(op, func(t *testing.T) {
			if entry.GoDriftSkip != nil {
				t.Skipf("known drift (reconciled by bead b631c8 / A-2): %s", *entry.GoDriftSkip)
			}
			if entry.GoBinding == nil {
				t.Fatalf("fixture %q has go_drift_skip=null but no go_binding — fixture authoring error", op)
			}

			decode := decoderFor(*entry.GoBinding)
			if decode == nil {
				t.Fatalf("unknown go_binding %q (add a case in decoderFor or fix the fixture)", *entry.GoBinding)
			}

			if err := decode(entry.Response); err != nil {
				t.Errorf("decode response into %s failed: %v\nresponse=%s",
					*entry.GoBinding, err, string(entry.Response))
			}
		})
	}
}
