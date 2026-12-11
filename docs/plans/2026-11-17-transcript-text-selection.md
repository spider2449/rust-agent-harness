# Preserve transcript text selection

Desktop pointer activation currently schedules native WebView focus recovery on
every primary pointer press, including presses in an already active window.
Limit the pointer activation bridge to editable elements so dragging transcript
text can retain native selection. Preserve editor activation and title-bar IME
recovery. Tao's window focus flag alone is insufficient because WebView child
focus can clear the parent window's focus flag.
Also skip automatic composer focus restoration while a text selection exists.

Validate editor activation, transcript pointer input, and selected-text focus
preservation with deterministic JavaScript regression tests. Run
Desktop tests, JavaScript checks and a Desktop build.
No ADR, service contract, protocol or dependency changes are required.

On 2026-12-11, native mouse dragging selected transcript text in WebView2 while
the Desktop window was active and after Alt+Tab. In both cases, Ctrl+C put the
exact selection on the Windows clipboard. A temporary Desktop test build
observed the selection and copy events, and the test restored the prior clipboard
contents after each check.
