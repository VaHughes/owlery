#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# What every one of these scripts needs before it is worth running.
#
# Sourced, not executed. It exists because of a false pass: `delete.sh` reported
# "ok: Enter without reading kept the file" on a run where the rig was down, the
# window never got past the host-key error, and no pane was ever drawn. The file
# was still there because *nothing had happened* — which is the one way a
# negative assertion can be satisfied without the feature working at all.
#
# So the rule these scripts follow is the one `scripts/uitest/README.md` already
# states about failing: a check that cannot fail asserts nothing, and a check
# that passes when the application never started is worse than absent, because
# it is read as evidence.
#
# Unlike the Rust integration tests, these do **not** skip when the rig is down.
# Those run in CI, where a red build nobody can fix trains people to ignore red.
# These are run by hand, by someone who meant to run them — for whom a silent
# skip is the same false comfort in slower form.

uitest_preflight() {
    local repo=$1 rc=0

    # Marks every Owlery these scripts start, so a window rule of your own that
    # sizes Owlery's windows can leave test windows alone, by
    # reading it from /proc/<pid>/environ.
    export OWLERY_UITEST=1

    if ! (exec 3<>/dev/tcp/127.0.0.1/2222) 2>/dev/null; then
        echo "ABORT: nothing listening on 127.0.0.1:2222 — run ./spike/rig/setup.sh"
        rc=1
    fi
    for bin in owlery owlery-daemon owlery-askpass; do
        if [ ! -x "$repo/target/debug/$bin" ]; then
            echo "ABORT: $repo/target/debug/$bin is missing — run: cargo build"
            rc=1
        fi
    done
    for tool in hyprctl wtype grim; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "ABORT: $tool is not installed"
            rc=1
        fi
    done
    # `io.owlery.Daemon` is one name on one bus, so a daemon that is already
    # there keeps it and the one these scripts start is talked past. That used
    # to mean a second checkout; since the app was installed for real it also
    # means the user's own service, which is running on this machine all day and
    # knows nothing about the rig's ssh config. The window comes up, the panes
    # fill, every transfer fails with "Could not resolve hostname spike-direct",
    # and nothing says why — the failure is in the wrong daemon's log.
    # Asked as "does it have an owner", not read off `busctl --user list`: since
    # the package installed a D-Bus activation file, that list shows the name as
    # `(activatable)` with nobody running, and a grep for it aborted every
    # script on a machine with Owlery installed (2026-12-08).
    if busctl --user call org.freedesktop.DBus /org/freedesktop/DBus \
         org.freedesktop.DBus NameHasOwner s io.owlery.Daemon 2>/dev/null | grep -q 'true'; then
        echo "ABORT: something already owns io.owlery.Daemon — this script's daemon"
        echo "       would be ignored. If it is your own service:"
        echo "         systemctl --user stop owlery-daemon"
        rc=1
    fi
    return $rc
}

# `cargo clippy` does not produce a binary, so a run straight after a clippy
# pass exercises the *previous* build — which cost a confusing round of
# debugging a fix that was already correct. This is that gotcha, enforced.
uitest_fresh_build() {
    local repo=$1
    local newest
    newest=$(find "$repo/crates" -name '*.rs' -newer "$repo/target/debug/owlery" -print -quit 2>/dev/null)
    if [ -n "$newest" ]; then
        echo "ABORT: $newest is newer than target/debug/owlery — run: cargo build"
        return 1
    fi
    return 0
}

# Put the test's window back in the shape these scripts were written against:
# floating, at the size the app chose. A window rule of your own may tile or
# maximize every Owlery window, the fixed-size connect card included. Hyprland
# then reports the whole monitor while GTK draws only the card in its corner,
# and every coordinate measured from the window's bottom or right edge lands on
# wallpaper. This changes only the test's own window, never the desktop's
# rules. Call it after each launch, once the window has mapped, and again after
# anything that maps a new main window.
uitest_float_owlery() {
    # Every Owlery window, dialogs too: the rule asks for `modal = false`, and
    # Hyprland reports GTK's dialogs as not modal, so Settings opened maximized
    # with the card drawn in its corner and `settings.sh` averaged the wallpaper
    # into its luminance check.
    local addr fs fl moved=0
    while read -r addr fs fl; do
        [ -n "$addr" ] || continue
        if [ "$fs" != "0" ]; then
            hyprctl repl "return hl.dispatch(hl.dsp.window.fullscreen({ mode = \"maximized\", window = \"address:$addr\" }))" >/dev/null
            moved=1
        fi
        if [ "$fl" = "False" ]; then
            hyprctl repl "return hl.dispatch(hl.dsp.window.float({ action = \"enable\", window = \"address:$addr\" }))" >/dev/null
            moved=1
        fi
    done < <(hyprctl clients -j | python3 -c "
import json,sys
for c in json.load(sys.stdin):
    if c['class']=='io.owlery.Owlery':
        print(c['address'], c['fullscreen'], c['floating'])")
    [ $moved = 1 ] || return 0
    # Let the compositor and GTK agree on the new sizes before anyone measures.
    local last="" n=0 g
    for _ in $(seq 1 400); do
        g=$(hyprctl clients -j | python3 -c "
import json,sys
print([(c['fullscreen'], c['floating'], c['size']) for c in json.load(sys.stdin) if c['class']=='io.owlery.Owlery'])")
        if [ "$g" = "$last" ]; then n=$((n+1)); else n=0; last=$g; fi
        [ $n -ge 25 ] && break
    done
}
