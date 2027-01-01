TRust fork of Wasmi 2.0.5 (crates.io release), with wasmi_core, wasmi_ir and
wasmi_collections 2.0.5 vendored beside it (vendor/wasmi_*-2.0.5). The crates
started from the pristine crates.io sources; README.md files were omitted.
Local changes, carried over from TRust's Wasmi 1.1.0 fork and adapted to the
2.0 register-machine IR, its byte-encoded operators and tail-call dispatch:

wasmi_core
- Memory: `share` (unsafe) moves the bytes into an `Rc<RefCell<Vec<u8>>>`
  (`SharedBytes`, TRust JS's ArrayBuffer Data Block type) without copying, so the
  embedder's `Memory.buffer` is identified with the memory (WebAssembly JS API
  #memories). A shared buffer reads the live `Vec` header on every access and
  grows by resizing the shared `Vec`; it fails growth instead of aliasing a
  borrow held by the other owner. (This replaced the 1.1 fork's dirty-range
  tracking, which every interpreted and native store paid for so that TRust
  could mirror memory into a separate ArrayBuffer.)
- `i8x16.shuffle` uses one table lookup per lane instead of a branch per lane;
  RawVal <-> V128 conversions are `#[inline]`.
- `ValType::ExnRef`, `RefType::Exn`, `TrapCode::NullExceptionReference` and
  `Table::raw_elements` for exception handling.

wasmi_ir
- Exception-handling operators: legacy (`ExceptionTry`, `ExceptionCatch`,
  `ExceptionCatchAll`, `ExceptionThrow`, `ExceptionRethrow`,
  `ExceptionDelegate`) and standardized (`ExceptionTableCatch`,
  `ExceptionTableCatchRef`, `ExceptionTableCatchAll`,
  `ExceptionTableCatchAllRef`, `ExceptionThrowRef`), and size reservations for
  the generated code that include them.

wasmi
- Config: `native_jit(bool)` (default on with the `native-jit` feature; never
  with fuel metering), and the EXCEPTIONS and LEGACY_EXCEPTIONS validator
  features. Browser toolchains (for example the .NET runtime used by Blazor)
  still emit the legacy proposal.
- Legacy exception handling (exception-handling proposal,
  document/legacy/exceptions/core/exec.rst): tag sections, translation of
  try/catch/catch_all/throw/rethrow/delegate, and execution. A `try` installs a
  handler whose coverage is its encoded body; unwinding validates the throw or
  call site of each frame against it, so branches, returns and tail calls out of
  a body need no bookkeeping.
- Tags (WebAssembly 3.0 exec/modules.rst `alloc-tag`, valid/matching.rst
  `match-tagtype`; src/tag.rs): `Tag`/`TagType` are store objects and
  `Extern::Tag`/`ExternType::Tag` externs. Modules import tags (the tag index
  space starts with them; types must be equal) and export them; each
  instantiation allocates fresh tags for the module's definitions, and the host
  allocates tags with `Tag::new` (`tag_alloc`). Exceptions are identified by
  their tag address, so a catch clause catches the exceptions of every instance
  that shares the tag. Instances keep their tag index space in the instance
  header (`InstanceEntity::get_tag`, `ThinPtr::get_tag`).
- Standardized exception handling (WebAssembly 3.0, exec/instructions.rst
  `exec-try_table`, `exec-throw_ref`): `try_table` installs a handler like a
  `try`; its catch clauses (`catch`, `catch_ref`, `catch_all`,
  `catch_all_ref`) are dispatched behind the body and branch to their labels.
  `exnref` is a value type (`Val::ExnRef`, `Ref::Exn`, `ExnRef`) for locals,
  globals, tables, element segments, parameters and results; `(ref exn)` and
  `noexn` types share its representation. One exception passes legacy and
  standardized handlers alike. Exception instances live in the store
  (src/store/exn.rs) only once a reference to them exists; a conservative mark
  and sweep collection frees unreachable ones (roots: `exnref` globals and
  tables, the executing stack; references read by the host or held by a
  suspended resumable call are pinned; embedders may instead count releasable
  holds, `ExnRef::hold`/`ExnRef::release`).
- Exceptions across host functions (appendix/embedding.rst `embed-func-invoke`;
  WebAssembly JS API "call an Exported Function" step 11, "create a host
  function" step 3.10): an exception that no handler of an execution catches
  enters the store and ends it with `ErrorKind::Exception` (`Error::exception`,
  `Error::as_exception`), carrying one hold for the embedder. A host function
  that returns such an error raises its exception at the call operator of its
  caller (a tail-called host function at its caller's caller), where Wasm
  handlers catch it; raising releases the transferred hold. Host traps stay
  uncatchable. `ExnRef::new` (`exn_alloc`, held once and collecting when due),
  `ExnRef::tag` (`exn_tag`), `ExnRef::fields`/`ExnRef::field` (`exn_read`),
  `ExnRef::addr`/`ExnRef::from_addr` (exception addresses for embedder caches)
  and `Store::visit_exception_references` (which held exceptions Wasm still
  reaches, and the exception references in exception fields) serve the
  WebAssembly JS API's Exception objects.
- WebAssembly JS Promise Integration (js-promise-integration@5b247b1,
  document/js-api/index.bs:1430-1530, https://webassembly.github.io/js-promise-integration/js-api/#jspi).
  `ResumableCallHostTrap::resume_with` accepts a host exception as well as
  results, restoring the stack to raise it at the original call instruction.
  `stack_bytes` and `visit_function_references` let the embedder account for
  suspended stacks and trace the funcrefs in their locals during collection.
- Public API: `Memory::share`, `SharedBytes`,
  `Store::visit_function_references` (conservative function-liveness groups
  and funcref roots, including stored exception fields, for an embedder's
  wrapper-identity GC), Eq/Hash on
  Func/Global/Memory/Table handles, and module import/export iteration in
  declaration order (WebAssembly JS API).
- Native hot-region compiler (`native-jit` feature, little-endian 64-bit
  AArch64/x86-64; cfg `wasmi_native_jit` from build.rs): src/engine/native_jit*
  compiles runs of supported operators starting at control-flow entries with
  Cranelift 0.138.0. The handler in src/engine/executor/handler/native.rs
  observes branch targets, callee entries, return addresses and execution
  starts, and runs compiled regions. Once the region cap is reached, entries
  test its bit filter inline and look regions up in an immutable map, without
  warming counters. The script `trust/gen_native_decode.py` generates
  `src/engine/native_jit/decode_table.rs` from the executor's handler tables.
  Tests are in `src/engine/native_jit/{tests.rs,tests/simd.rs,spec.rs}`.
- Tests: tests/integration/{module_metadata.rs,legacy_exceptions.rs,
  exceptions.rs,wast_script.rs} and src/store/exn.rs. The official
  exception-handling scripts run with their registered modules and tag
  imports; only directives that need typed function references or GC rec
  groups (proposals Wasmi does not implement) are skipped.
- Stack-safe dispatch: optimized builds pass control between handlers with
  sibling calls, which LLVM drops when a handler local's address escapes. The
  native-entry hook and the exception handlers keep their state in the store
  and call out-of-line helpers with scalars only (`raise_host_exception`,
  `end_with_uncaught_exception`). Wasmi 2.0.5 grows memory and tables out of
  line and reloads the default memory cache when a grow through an alias
  changes the underlying buffer. TRust builds these crates non-incrementally
  in its release profile because incremental builds disable the cross-crate
  inlining the handlers rely on.

Not carried over: the 1.1 fork's cache of the last nonzero global address.
Wasmi 2.0 resolves every global through the instance's warmed handle table in
constant time.

Verification commands are in TRust's DIAGNOSTICS.md ("WebAssembly").
