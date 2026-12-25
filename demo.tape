# SysWatch — the full tabbed view.
#
# Story: something kept the machine busy a moment ago. Tour the tabs, jump
# back to when it started, and see every tab show that moment.
#
#   - HOME is redirected to a scratch tree (see scripts/demo-lite-env.sh, whose
#     config suits this view too), so the recording neither depends on the
#     operator's config nor changes it.
#   - The burst is real load: fourteen `yes` for eight seconds, enough to pass
#     half of a 24-core machine and open an incident. More cores need more.
#   - The first half minute is hidden, so the graphs have a history to show.
#
# Record with:  vhs demo.tape
# Needs: ./target/release/syswatch, vhs, curl, scripts/demo-lite-env.sh.

Output demo.gif

Set Shell "bash"
Set FontSize 14
# 130x44 on Linux; other fonts give other sizes, see demo-dense.tape.
Set Width 1222
Set Height 870
Set Theme "Catppuccin Mocha"
Set TypingSpeed 30ms
Set Framerate 18
Set Padding 10

Hide
Type "export PATH=$PWD/target/release:$PATH"
Enter
Type "export HOME=$(./scripts/demo-lite-env.sh)"
Enter
Type "yes > /dev/null & yes > /dev/null &"
Enter
Type "curl -s -m 120 --limit-rate 3M http://archive.ubuntu.com/ubuntu/dists/noble/Contents-amd64.gz -o /dev/null &"
Enter
Type "(sleep 16; for i in $(seq 14); do timeout 8 yes > /dev/null & done; wait) &"
Enter
Type "clear; syswatch --tick 250"
Enter
Sleep 32s
Show

# [1] Overview — live, the burst just over.
Sleep 5s

# [2] CPU — the whole and each core, on one time axis.
Type "2"
Sleep 4s

# [3] Memory — what holds it, by program.
Type "3"
Sleep 4s

# [5] Procs — programs, each with its history. Enter opens one.
Type "5"
Sleep 2500ms
Down@300ms 2
Sleep 1s
Enter
Sleep 3s

# [0] Timeline — `[` jumps to the start of the incident.
Type "0"
Sleep 3s
Type "["
Sleep 2500ms
Right@150ms 12
Sleep 2500ms

# The other tabs follow to the same moment.
Type "1"
Sleep 4s
Type "5"
Sleep 4s

# Back to now: `]` past the last incident. (vhs has no End key.)
Type@200ms "]]]"
Sleep 2s
Type "1"
Sleep 3s

Type "q"
Sleep 500ms

# Clean up the background load (hidden): only this shell's own jobs.
Hide
Type "kill $(jobs -p); clear"
Enter
Sleep 500ms
