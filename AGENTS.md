# Agent Constraints

## Scope

- Stay within the requested scope. Report unrelated findings separately and preserve work by the user and other contributors.
- Commit only when requested. Include only the authorized changes, even when other changes are already staged.

## Simplicity

- Build for concrete desktop needs. Feature parity with niri or any other compositor is not a goal.
- Prefer existing Rust and Smithay facilities. Justify new dependencies, configuration options, background services and compatibility layers with a current use case.
- Favor code that is easy to understand, change and remove. Avoid extension points for hypothetical requirements.

## Efficiency

- Account for allocations, copies, locks, system calls, wakeups and GPU submissions. Keep input handling, layout and rendering non-blocking and allocation-light.
- Prefer event-driven work. Coalesce redundant updates without losing input order or delaying required protocol responses. Avoid idle polling and continuous redraws of static content.
- Skip unnecessary work for hidden content and disabled features. Give caches explicit owners, growth bounds and invalidation rules.
- Support performance claims with a workload and baseline. Report repeated timings and variability, or counts and bytes for deterministic changes.

## Compositor

- Give each piece of state a clear owner. Keep protocol bookkeeping separate from window policy. Equivalent operations should behave consistently across input bindings and IPC.
- Keep layout in logical coordinates. At fractional scales, round shared edges consistently and check that pointer hit testing and cursor hotspots match the displayed result.
- Prefer nested sessions for desktop checks. Direct test clients and synthetic input only to the isolated session. Without explicit permission, never replace the running desktop, take over a seat or change the user's session configuration.

## Validation and Evidence

- For Rust changes, run `make lint` and exercise changed behavior with focused tests. Use a direct smoke check when no suitable test exists.
- For dependency or build changes, check affected targets and feature combinations, including disabled branches. Run `cargo build --locked` when linking matters.
- Verify visible changes on the affected surface. Distinguish nested results from hardware validation and report what remains untested.

## Tests

- Keep tests deterministic, isolated and runnable both individually and in the full suite. Avoid dependencies on personal configuration, live desktop state or incidental timing.
- Keep pure layout and state tests independent of a Wayland server, GPU and physical outputs.
- Assert observable outcomes for supported inputs and reachable event sequences, not implementation details or test counts.

## Documentation

- Write the project name as `nagi` in prose, headings, comments and user-facing strings, even at the start of a sentence. Preserve the case of code identifiers such as `Nagi`, `NagiShellV1` and `NAGI`, including in documentation.
- Document lasting behavior, constraints and design decisions. Distinguish plans from implemented features. Link to the authoritative explanation rather than duplicating it.
- Keep session history, implementation logs and routine check results out of project documentation.
- For documentation-only changes, check relevant formatting, links and commands. Render changed AsciiDoc; no Rust build is needed unless verifying a documented command.

## Commits

- Use a concise English Conventional Commit subject with a scope when useful. Omit the body when the subject suffices.
- Use `- ` lines for meaningful changes or rationale, without blank lines between items or terminal punctuation. Do not repeat the subject or enumerate the diff.

## Storage

- Keep build outputs and large temporary artifacts under the repository's `.cache/`. Avoid large writes to memory-backed filesystems such as `/tmp`.
- Check available space before generating large artifacts and memory pressure before intensive workloads. Bound cache growth and pause if resources are insufficient.
- Remove only confirmed task-owned temporary files that are no longer in use. Preserve shared artifacts.
