# Optional PySD interval bridge source

This directory now contains the eight interval implementation modules required
by `rena-causal-legacy-sd`. They are regenerated **NEW_SOURCE_IDENTITY-stage552/1**
sources. The removed Stage551 owned Python package was not recovered. No old
implementation digest, original log, physical-stop PASS or whole-model baseline
is evidence for these new source bytes.

The registered scalar compiler, unit checker, bounded arithmetic grammar and
XMILE exporter remain the mathematical input authority. The isolated worker
uses actual PySD 3.14.3, Euler and the original whole-model XMILE/global settings.
Each interval restores all stock state, fixed parameters and raw engine time
from the full checkpoint, retaining nominal sample time and sampling origin
separately. Extra stateful objects are Unsupported. No batch prefix replay,
pickle, arbitrary Python equation or alternate integration engine is used.

The fixed host invocation is:

```text
trusted-python -I -B -X pycache_prefix=PRIVATE_EMPTY_DIR interval_bridge.py request.json response.json cancel.marker trusted-engine.json ROOT_PID parent-anchor.json
```

The four operations are describe, validate_checkpoint, compute and
validate_output, using the existing closed Rust wire contracts. Engine identity
is supplied separately by trusted startup configuration, checked against actual
PySD source bytes, all seventeen adapter files and runtime versions on every CLI
invocation. Rust's optional metadata reuse also pins the full relevant dependency
implementation inventory. The explicit `rena-sd-pysd-implementation-assets/2`
identity domain adds `errors.py`, `http.py` and `__init__.py`; old fourteen-file
EngineRefs are historical, not aliases. See [source-only startup](INTERVAL_SOURCE_ONLY.md)
for private empty bytecode-prefix propagation and the interpreter trust boundary.
Canonical Python checkpoint bytes and digest are
returned verbatim; Rust must not recalculate this digest in its serde domain.

SourceOrigin binds original provenance but confers no permission. Current
Scope/Source/Grant/actor/lease/resource/monotonic checks remain in Rust. The Python
bridge never registers a price, executable, world role or recoverable run clock.
No quote/fee fields are added. A numeric sample tick is not an event sequence.

Windows pins root PID creation time and held process handles; only one exact
hash-pinned venv launcher relay is allowed. Worker creation is suspended until
assignment to an owned kill-on-close Job. Linux pins the original parent with
pidfd and uses a separate subreaper guardian to kill/reap only its own descendants.
Cancellation and expiry are static error codes, with false cleanup flags when
physical shutdown cannot be confirmed. Metadata operations create no model
worker; their cleanup flags report that absence, not a past cached process stop.
Private live/terminal sidecars record the actual process ownership observation.

Pure tests cover closed input, exact source/engine/whole-checkpoint identity,
stock/parameter domains, non-dyadic raw-vs-nominal clock retention, canonical
bytes, global grid, microstep budget and full column projection. Their numeric
rows are synthetic validation fixtures, not PySD execution or integration proof.

## Required fresh Root verification

1. Apply these sources to the repository. Pin the interpreter and bridge SHA256.
   Generate a new EngineRef by calling `rena_sd.interval_identity.engine_ref()`
   with the actual chosen interpreter and registered repository package. Do not
   reuse the removed package's digest. Preserve the new file's original bytes.
2. With a fresh private source archive/model input, run the original registered
   whole-run worker to create a new actual baseline. Keep dyadic and non-dyadic
   origin/dt cases separate. Historical baseline files are not regenerated logs.
3. Select the existing ignored Rust `actual_cli` test with the fresh engine,
   original model and whole-run files; verify two intervals, complete stock/unit/
   clock state, canonical bytes and all original columns against that baseline.
4. Re-run real managed Native two-Step admission/claim/CAS/ledger/cleanup with
   unchanged 60s Run / 30s step / 30s lease and actual Source withdrawal/cold
   restart. Metadata reuse is optional and never a permission or clock cache.
5. Verify actual cancellation, deadline, original-parent death, venv relay and
   process-tree cleanup on Windows and Linux. Existing guardian/Job cleanup
   waits are inherited bounds; inability to prove cleanup within Rust's original
   grace must remain Interrupted, not an enlarged deadline or a guessed success.

Until these fresh execution and physical-stop gates pass, this is registered
source candidate plus pure checks, not delivery of the old verified engine.
