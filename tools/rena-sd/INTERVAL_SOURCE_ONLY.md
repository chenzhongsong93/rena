# Trusted source-only execution boundary

Each Rust CLI invocation creates a new private `python-cache` directory inside
its owned tempfile, before spawning the interpreter. The fixed startup arguments
are `-I -B -X pycache_prefix=<private empty directory>`. This is host process
configuration; no request body selects the prefix or any executable/code asset.

`-B` alone prevents cache writes but does not prevent reading existing bytecode.
The pure counterexample writes a timestamp/size-valid old pyc, then changes the
source while preserving the validated stamp/size. `SourceFileLoader.get_code`
still obtains old code under `dont_write_bytecode`; the private empty prefix
redirects lookup, obtains current source and writes no bytecode. The test never
executes either code object, starts an interpreter child or imports PySD.

Bridge, worker and Linux guardian validate the startup mode and empty prefix
before importing `rena_sd` when run as scripts. Child launches retain `-I -B`
and the same actual prefix. Because cache writes are disabled, that namespace
stays empty across model translation, worker and guardian execution. A bad
trusted startup fails closed before adapter import; it is not a model failure.
Rust's original timing/cancellation/lease/resource checks and cleanup grace stay
unchanged. Extra compilation cost must pass the original actual budget gates.

This closes the pre-existing site-packages/adapter pyc lookup path without
increasing the 4096-file/512MiB CodePins limits or inventing a new loader. The
17-source implementation-assets/2 domain and existing four runtime/native
inventories remain real assets pinned by CodePins. Their hashes are not Source
permission, deadlines, compute caches or current process cleanup evidence.

CPython initialization and stdlib loaded before this script, the interpreter's
DLLs/standard library, and dependencies outside the enumerated four runtime
packages remain part of the trusted interpreter/environment boundary. This
patch does not claim that every Python dependency is in CodePins. The private
directory requires the same trusted host filesystem ownership as the existing
private CLI request/engine/parent files; a compromised host principal able to
write that directory is outside this boundary.

New actual EngineRefs must be generated using the registered new source and
the chosen actual interpreter. Root should also use `-B -X pycache_prefix` with
a fresh private directory for that trusted identity-generation process and
fresh whole-run baseline. Old implementation-assets/1 references/checkpoints
remain original historical records; never rewrite their hashes/canonical bytes.

Required actual gates: metadata-reuse SDK initialization, whole/two-interval
columns/time/unit comparison, Windows/Linux cancel/deadline/root-parent loss,
and same-budget managed two-Step admission/claim/CAS/cleanup. This owned packet
has pure checks only; it is not actual process or SDK evidence.
