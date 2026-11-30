# File prefixes in generic command completion

## Status

Implemented.

## Context

Typing `XXX` in a directory containing `XXXXXX_AAA` could recall
`XXXXXX_YYY` from another directory. This also affected operands of commands
without a dedicated semantic completion source.

## Evidence

The [shared engine](../../../../nebula_app/src/display/suggest_engine.rs)
returned immediately on an inline history hit and placed history first in a
popup. The [path source](../../../../nebula_app/src/completion/paths.rs)
also skipped bare first words on WSL and SSH.

## Decision

Use the parsed word at the cursor to distinguish a filename prefix from an
empty argument. In generic completion, rank matching path edits first for a
nonempty prefix. An empty argument retains whole-line recall priority.
A remote directory lookup in progress defers history for that prefix.
Available command suggestions can still be shown while the directory loads.

## Rejected alternatives

Scoping all command history to a directory would lose useful recall across
projects. Reordering only the popup would leave inline Tab accepting the stale
history suffix.

## Consequences

A prefix can require a directory lookup even when history matches. GPUI uses
its existing cancellable worker, and remote lookups share the existing
environment-scoped directory cache. A known command's semantic argument rules
continue to select their own sources.

## Validation

The shared engine regressions cover a bare word, an unknown command's operand,
history fallback, and pending and populated WSL/SSH directory caches. The
[GPUI Tab regression](../../../../nebula_app/src/gpui_shell/terminal/view/startup_tests.rs)
checks the bytes sent to the terminal input channel.

## Supersedes

The whole-line history precedence for typed prefixes in the
[literal path edit decision](2026-09-30-literal-path-edits.md).

## Revisit when

The shell can provide a ranked set of candidates for the active word.
