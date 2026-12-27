# Security

This page describes what a target can see and do while rembro is connected to it, and the risks that come with `--debug`, display and sound forwarding, and `--trust-target-ca`.

## What the target can see

When the browser runs here for any target but `local`, the agent in the target resolves every host name and makes every connection for it. Whoever controls the target can see which hosts and ports the browser contacts, and the contents of plain HTTP. HTTPS stays encrypted between the browser and the site unless you use `--trust-target-ca`. The browser's profile, with its cookies and history, stays on this machine.

With `--remote`, the browser and its profile live in the target, so the target has its cookies, history and everything it shows.

In a chain of targets, the session passes through every target before the last, so each of them can see and change it as the last one can. Hosts that `ssh -J` jumps through are the exception: they forward an encrypted SSH connection.

rembro answers no requests from the agent. The agent sends rembro exit statuses and URLs to open. It can open one stream for the stdout and one for the stderr of each program that rembro started, and rembro prints what comes on them. It can open connections back to this machine only to the endpoints the session set up: the debugging endpoint, the waypipe socket, the X11 display and the sound server. rembro checks each connection to the X11 display and each command to the sound server, as described below. It forwards no cameras or other devices of this machine.

Each session gets a new profile unless you name one, and `REMBRO_PROFILE` doesn't apply with `--debug`, so a program that drives the browser gets the cookies of a profile you use only when you pass that profile with `--profile` or `--fork`. Named profiles are kept for each target separately. [Profiles](usage.md#profiles) has the details.

## Debugging

`--debug` exposes the browser's debugging endpoint on the target's loopback. The endpoint has no authentication, so any program in the target that can reach that loopback can use it, including other users' programs on a shared host.

Without `--remote`, the browser runs on this machine, and a program in the target that drives it can do these things here:

- Read any file the browser can, through `file://` URLs, and the profile's cookies.
- Write files, since the debugging protocol chooses where downloads go. A file in a directory such as `~/.config/autostart` runs the next time you log in, so this amounts to running programs as you.
- Open servers that this machine can reach, in a browser context that goes around rembro's proxy. In Chromium those are the ones on its 127.0.0.1. In Firefox, and in any browser with `--loopback-only`, they include others on this machine's networks.
- Record from the camera and microphone, since the debugging protocol can grant a page the permission without asking you.

rembro prints a warning that says so, and doesn't prevent any of it. If you don't trust the target, use `--remote --debug`, which keeps the browser and its endpoint inside the target.

## X11

For X11, rembro listens on `127.0.0.1:60NN` in the target and relays each connection to this machine's X server. By default it asks the X server for an untrusted cookie through the SECURITY extension, as `ssh -X` does, and revokes it when the session ends. The X server also deletes the cookie after five minutes with no client connected.

Untrusted programs can read other clients' window properties, but can't capture other windows, send them input, change their properties or server settings, or use extensions other than BIG-REQUESTS and XC-MISC. Typing, pasting into the program and resizing work, but copying out of it into other applications does not, and touchpad scrolling and keyboard layout switching may behave differently.

The relay refuses any connection that doesn't present the cookie it handed out, whatever access the X server would grant. The program finds the cookie in an Xauthority file that only its user can read.

`--x11-trusted` hands over your own cookie instead, which gives the target the same access to your display that `ssh -Y` does: it can see and type into every window. rembro prints a warning when that happens. It also falls back to your own cookie, with the same warning, when the X server can't make an untrusted connection.

## Wayland

A Wayland compositor doesn't let ordinary programs see other windows or type into them, and a program can read the clipboard only while one of its windows has the focus. Some compositors, such as sway and KWin, also offer protocols for taking screenshots, watching the clipboard or sending input to other windows, and don't always check which program uses them.

rembro therefore starts waypipe here with `--secctx`, which asks the compositor to treat the target's programs as it treats sandboxed ones. In sway 1.12, `grim` could take a screenshot from the target without it and is refused with it, and in both sway and KWin 6.8 so is `wl-paste --watch`, which follows the clipboard. The compositor decides what sandboxed programs may do.

This needs waypipe 0.9.2 or later on this machine and a compositor that has the `wp_security_context_manager_v1` protocol. Where either is missing, rembro starts waypipe without `--secctx`, and prints a warning if the compositor offers protocols of that kind. GNOME's compositor has neither the security protocol nor the others, so there is no warning on GNOME.

## Sound

For `--remote` and `rembro run`, rembro forwards this machine's sound server to the target. Programs there can play sound, but can't record it unless you pass `--microphone`. `--no-audio` forwards no sound at all.

rembro reads the PulseAudio protocol on its way through, and passes on only the commands that it knows playback needs. It answers any other command with "access denied". With `--microphone` it also passes on those that recording needs. With or without the flag, the target can't load modules into the sound server, which could write files or open ports here, and can't change the volume of this machine's outputs or its default devices, or act on other programs' streams. Programs can set the volume of their own streams, which also moves the output's volume where PulseAudio's `flat-volumes` setting is on (it is off by default). On an output that is set up to take encoded sound, such as AC-3 over HDMI, a program in the target that plays it has the output to itself, at full volume, until it stops.

`--microphone` lets programs in the target record from every source that the sound server has. Those include the monitor of each output, which carries whatever this machine plays. Without the flag, programs find no sources, so a browser in the target reports that there is no microphone. rembro prints a message the first time a program tries to record anyway.

Some things about this machine still reach a target that can only play sound: the names and settings of its outputs, the names of the default output and input, notice that something in the sound server has changed (such as another program starting to play), and the user name and host name under which the sound server runs. The sound server's cookie stays here.

Programs describe themselves and their streams with properties such as a name and a title. rembro puts the target's name in front of a program's name, as in `[docker:web] Firefox`, which is also what volume controls show. Sound servers remember the volume of a program's streams by that name, and whether they are muted, so a program in the target could otherwise mute a program here by taking its name.

rembro removes the properties that it doesn't know, and those by which a program in the target could affect this machine:

- PipeWire writes a stream's sound to the file that `debug.wav-path` names, and PulseAudio loads the filter module that `filter.apply` names.
- PulseAudio mutes music while a stream whose `media.role` is a phone's plays. It also looks for a role in the `.desktop` file of the program that `application.process.binary` names.
- Sound servers remember volumes by role and by `application.id` too.
- WirePlumber looks for the process with the number in `application.process.id` on this machine.

## Trusting the target's CA certificates

A proxy that intercepts TLS, or an internal service with a private CA, presents certificates the browser here does not trust. `--trust-target-ca` makes the profile trust the CA certificates that an administrator added in the target: those in `/usr/local/share/ca-certificates`, `/etc/pki/ca-trust/source/anchors`, `/etc/ca-certificates/trust-source/anchors`, `/etc/pki/trust/anchors`, and `$NODE_EXTRA_CA_CERTS` unless that names the system bundle. It works with Chromium and Firefox, and only when the browser runs here. On Windows it works with Chromium only, since Windows has neither p11-kit nor NSS's `certutil` (Windows's own `certutil` is a different program).

Only that profile trusts them. rembro doesn't change `~/.pki/nssdb`, anything in `/etc`, or your other profiles.

- For Chromium, rembro adds them to the profile's own certificate store (`Default/ServerCertificate`, where chrome://certificate-manager keeps certificates you install), and leaves any you installed yourself alone.
- For Firefox, the profile's `pkcs11.txt` loads p11-kit's trust module with a bundle of the certificates, or, where p11-kit is missing, `certutil` adds them to the profile's `cert9.db`. On macOS rembro always uses `certutil`, which Homebrew's `nss` package provides.

Without the flag, rembro removes certificates that an earlier launch added. On a profile that rembro did not create, it removes them again when the browser exits. If the profile is open in another window, its trusted CAs stay as they were.

Trusting a target's CA lets the target read that profile's HTTPS traffic, so use it only for targets you trust with it.

## The SOCKS server

When the browser runs here for any target but `local`, rembro's SOCKS server listens on a random port on 127.0.0.1. On Linux it looks up each connection's owner in `/proc/net/tcp` and `/proc/net/tcp6`, and refuses connections from other users on this machine, which could otherwise use it to reach into the target. macOS and Windows don't show rembro who owns a TCP connection, so there it accepts every connection to that port, and while it runs, other users of the machine who find the port can reach the target through it.

## Pages opened from the target

The socket that `rembro-open` and the `xdg-open` wrapper use is in a directory that only your user in the target can open, `$XDG_RUNTIME_DIR/rembro` or `/tmp/rembro-UID`. Only `http` and `https` URLs without spaces or control characters are accepted, at most ten every ten seconds. The agent in the target checks each URL, and rembro on this machine checks it again, because a compromised target could send anything, and a "URL" that starts with `-` would reach the browser as a command-line option. It also has a rate limit of its own, twenty pages every ten seconds, which a target that skips the agent's limit can't pass. That is twice the agent's so that pages which a slow connection delivers together still open.

The same socket lets the new agent of a session that has reconnected end the old one, with a random ID that belongs to the session. This doesn't protect the agent from your own user's programs in the target. Every agent that starts sends its session's ID to all the sockets in that directory, so a program that listens on one there learns it, and can then end the session's agent. rembro reconnects when that happens, except with `--remote` and `rembro run`, where the session ends. A program that runs as your user could also end the agent with a signal.

## Chromium as root

When the target runs a remote Chromium as root, rembro adds `--no-sandbox`, since Chromium won't start as root with its sandbox on, and prints a warning that the sandbox is off.
