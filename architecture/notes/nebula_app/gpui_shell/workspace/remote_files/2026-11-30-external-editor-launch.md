# SFTP external editor launch on Windows

## Status

Implemented in the SFTP file browser.

## Context

Opening a remote file uses its system file association after downloading an
editable copy. Reopening the same file must reuse that copy while it is watched.

## Evidence

Two Windows panic records identify the pinned GPUI revision's
`AsyncApp::update_entity` and `AsyncApp::update`. Both found the application
already borrowed before an unwind reached a native callback. The reporter
recalled opening or reopening a file through SFTP. Both branches called the
Windows shell inside a GPUI update. The records lack the outer native stack.

## Decision

Run the file association on a short-lived worker. On Windows the worker owns
its STA apartment and waits for the shell launch handshake before COM teardown.
The workspace awaits the result. It registers a watcher only after a successful
first launch and keeps each destination/path in flight through the handoff.
Each download owns a unique temporary directory. A reopen shares its directory
with the existing session until the worker returns, including on window close.

## Rejected alternatives

A foreground future that invokes the shell on the UI thread can still enter
its native message pump. Catching the resulting panic leaves the conflicting
application borrow in place.

## Consequences

Reopening reuses pending local edits. Launch failure releases a new temporary
copy and retains an existing watched copy. The shell may outlive its caller.
See the [Windows launch flag contract](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/ns-shellapi-shellexecuteinfow).

## Validation

The file-manager regressions exercise a blocked launch and a native Windows
missing-file error. The external-edit regression drops the workspace's session
while a reopen owns the copy and checks both its edited bytes and final cleanup.
The Windows file-manager suite (5 tests) and GPUI remote-file suite (33 tests)
passed. The reporting machine's editor and file association were not available
for an end-to-end reproduction.

## Supersedes

None.

## Revisit when

The platform provides an asynchronous file association API with equivalent
handoff and error semantics, or a native stack identifies another reentry path.
