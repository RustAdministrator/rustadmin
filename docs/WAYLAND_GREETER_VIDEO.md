# Physical GNOME greeter video trial

## DRM capture in 2.1.0.308

RustDesk's DRM greeter path exports the active scanout as DMA-BUFs and imports
them into the desktop video pipeline. RustAdmin uses the same approach with its
existing DRM service, codec negotiation, frame pacing and quality controls.
The existing service option `RUSTADMIN_ALLOW_DRM_CAPTURE=1` enables this path
on builds with `--drm`. GDM input still uses the companion and GDM handles the
OS password. [Upstream greeter change](https://github.com/rustdesk/rustdesk/commit/d829d1410)

After viewer authentication, the root RustAdmin greeter server requests capture
for the active local Wayland greeter session on `seat0`. The DRM service checks
the IPC peer, logind session ID and UID, and active kernel VT. It rechecks the
seat before and after exporting each frame. This release uses one connected,
active physical output at the greeter so the video and the input companion
refer to the same monitor. Builds with DRM capture disabled can still use the
PNG companion for video.

Revision 309 wakes a sleeping output both when discovering it and when opening
or reopening its DRM capture stream. The GDM companion handles the wake in the
active greeter and acknowledges it without taking a screenshot. The DRM service
uses its existing pointer wake if the companion is unavailable.

Keep SSH open while testing. Install the paired app and companion packages,
restart GDM to load the updated companion,
connect to GDM with the viewer and confirm the Quality Monitor reports DRM.
Try the usual FPS and codec controls, then sign in through GDM and verify the
viewer reconnects to the desktop. Repeat from a powered-down display if
available to verify display wake and capture together.

On AMD, revision 309 reached the GDM greeter and handed off successfully to
the signed-in Plasma Wayland desktop. The desktop's VA-API AV1 encoder then
restarted about once a second because each new stream reactivated startup
quality. Revision 310 keeps the startup quality state across encoder restarts
for the same viewer while still tracking the first rendered frame of each
stream. With hardware AV1 selected, verify that desktop video continues
after the initial quality change.

The revision 310 test sustained 30 fps with hardware AV1 on the 2560×1440
desktop. After logout, the viewer decoded the greeter stream advertised at
1920×1080 and submitted zero frames to its renderer. On this AMD GPU,
VA-API encodes 1920×1080 AV1 input as 1920×1082. Revision 311 checks the
encoded dimensions before selecting VA-API AV1 for sizes the driver can pad. It uses software
AV1 if the dimensions differ, with the same DRM capture and display geometry.
[Mesa VA-API AV1 size handling](https://chromium.googlesource.com/external/gitlab.freedesktop.org/mesa/mesa/%2B/c9a8dcd63ce2356d5c575f3c4149ba68bd5c8624/src/gallium/drivers/radeonsi/radeon_vcn_enc.c)

On revision 311, the viewer reconnected automatically after Ubuntu logout
and needed a manual reconnect after Plasma logout. In the Plasma log, about
130 ms elapsed between closing RustAdmin's connection manager and the desktop
server losing XWayland. The Windows log confirms that the viewer received the
close notice and retried one second later. That attempt hit a QUIC connect
timeout during the server switch and the viewer stopped retrying. Revision 313
handles that timeout in the existing bounded retry window for established
viewer sessions. Update the viewer, then check that the same window reconnects
to GDM after logging out from Plasma.

## Sign in to an existing locked Plasma session

On AMD with GDM 50.3 and RustAdmin 2.1.0.311, GDM's local Switch User path
started a physical Wayland greeter while the existing Plasma desktop stayed
locked and running. The active `seat0` session changed from Plasma `340` on
`tty2` to GDM `c5` on `tty1`. Session `340` stayed online, its `plasmashell`
process kept the same PID, and `DP-1` was on at the greeter.

The host-side test called GDM's `CreateTransientDisplay` method while the
locked Plasma desktop was the active local session.

```sh
busctl --system --timeout=8s call org.gnome.DisplayManager \
  /org/gnome/DisplayManager/LocalDisplayFactory \
  org.gnome.DisplayManager.LocalDisplayFactory CreateTransientDisplay
```

GDM owns the password prompt and can reactivate an existing session for that
account after authentication. [GDM session handoff](https://github.com/GNOME/gdm/blob/50.3/daemon/gdm-manager.c#L533)

Complete the round-trip test by connecting with RustAdmin, signing in as the
same user at the greeter, and checking that session `340` becomes active and
unlocked. The existing Plasma process should survive and the viewer should
resume on `DP-1`. The switch to GDM is verified. Returning to the existing
desktop through the viewer is pending.

Revision 316 requests the physical GDM sign-in screen on a new authenticated
remote-control connection to a locked local Wayland desktop. The host needs
its existing DRM opt-in, the GDM companion, and an effective keyboard grant
for the viewer. The viewer reconnects to the greeter and authenticates the
Linux account there. The host wakes a powered-down connector before serving
the greeter stream, even if DRM still reports a scanout for that connector.

Test with the 316 host and companion installed. Disconnect at the greeter,
wait for `DP-1` to power off, and connect again to verify that the same screen
wakes. Separately, lock the signed-in Plasma session, wait for the display to
power off, and connect. Verify that the viewer opens the physical GDM screen,
then sign in and check that the original Plasma session and processes resume.

On AMD with both 316 packages installed, the user confirmed wake on reconnect.
After the test, `DP-1` was on and GDM `c7` was active. The host journal shows
that `c7` started after Plasma session `340` logged out. This verifies the
greeter wake case. The automatic handoff from a still-locked Plasma session
needs a separate live test.

## PNG companion trial history

Revision 289 adds a video-only trial for the primary physical display at the GNOME Wayland greeter. The optional companion package adds a launch override for `org.gnome.Shell@gdm.service`. Its launcher uses a GNOME Shell resource overlay with the matching Ubuntu package version. After a GNOME Shell upgrade, the launcher starts the stock greeter until a matching companion is built. [GResource overlays](https://docs.gtk.org/gio/struct.Resource.html#overlays)

The companion checks the active logind session on `seat0` before and after each frame. It accepts local capture requests only from UID 0. RustAdmin checks the socket peer against the current Wayland greeter UID and requests its first frame after viewer authentication. Greeter sessions accept video refresh and feedback messages. Revisions 289 through 291 share video only.

## Build and inspect the packages

To build matching app and companion Debian packages in one command, run
`scripts/build_linux.sh --deb --greeter-companion` on a machine with the
compatible target GNOME Shell package installed. Add `--hwcodec` and set
`RUSTADMIN_LINUX_CODEC_ROOT` to select the app's FFmpeg codec prefix. Both
packages use `RUSTADMIN_LINUX_DIST_DIR`, which defaults to `dist/linux`.

To rebuild just the companion, run the standalone script.

```bash
bash scripts/build_greeter_video_deb.sh
```

For the AMD host, revision 288 remains available in `dist/linux` for rollback. Use SSH to install both revision 289 packages.

```bash
sudo apt install ./dist/linux/rustadmin_2.0.5.289_amd64.deb ./dist/linux/rustadmin-greeter-video_2.0.5.289_amd64.deb
```

## Check the physical display

Keep SSH open. Save work on the desktop, then log out of GNOME. From SSH, confirm the active session is the greeter.

```bash
session=$(loginctl show-seat seat0 -p ActiveSession --value)
loginctl show-session "$session" -p Class -p Type -p Seat -p Remote
```

The expected result is `Class=greeter`, `Type=wayland`, `Seat=seat0` and `Remote=no`. Connect with a viewer using the normal RustAdmin authentication. For the AMD host the viewer should show the greeter clock on `DP-1` and update as the minute changes. Verify that keyboard and mouse in the viewer have no effect during the video-only trial.

The first test with revision 289 reached the physical Wayland greeter, and the host captured and sent 1920×1080 frames using hardware AV1. The viewer reported that video was unavailable. Revision 290 limits the greeter connection to software VP9 for the next test. The installed 289 companion is compatible with revision 290.

During the VP9 test the viewer showed black and the kernel reported `DP-1` connected with `dpms Off`. Setting Mutter's `PowerSaveMode` to `0` enabled the output, but the viewer stayed black. The user rebooted and GDM automatic login restored the physical Wayland desktop. A raw frame from the greeter is still needed to locate the black image in the capture pipeline.

The staged 290 companion also dismisses GNOME Shell's idle lightbox when an authorized capture finds the greeter blanked. It wakes a powered-off output and waits briefly for repaint before capturing. Install it before the next logout to test both parts of wake-up together. The existing GDM authentication screen remains in use.

On 2026-12-03, the installed 290 host and companion reached the physical Wayland greeter on `seat0`. The raw capture socket returned a 1920×1080 PNG showing the Ubuntu login screen and clock, with `DP-1` enabled and powered on. The RustAdmin viewer stayed at **Connecting** after logout. The login screen image is available from the greeter, and delivery to the viewer still needs verification.

All six viewer attempts passed authentication and left an `xrandr --query` process waiting under the host. The greeter login handler was waiting for that resolution query before replying to the viewer. Revision 291 advertises the captured monitor size directly. From SSH at the repository, install the 291 host package alongside the existing 290 companion and restart RustAdmin.

```bash
sudo apt install ./dist/linux/rustadmin_2.0.5.291_amd64.deb
sudo systemctl restart rustadmin.service
```

The AMD host running revision 291 and the 290 companion displayed the physical GNOME login screen in the viewer. The clock advanced, confirming live video after logout. Keyboard and mouse were disabled in this video-only test.

## Check greeter keyboard and mouse

Revision 292 stages keyboard and mouse control for one authenticated viewer with the host's keyboard permission. The companion applies events inside the active physical GDM compositor and releases held keys and buttons when the viewer disconnects. GNOME handles account authentication. The RustAdmin service currently changes server processes when the user session starts, so reconnect to the signed-in desktop if the viewer closes.

From SSH at the repository, install both packages and restart RustAdmin and GDM. On the AMD host, GDM can sign in automatically after this restart. If it does, connect to the physical desktop and log out once to start the updated greeter.

```bash
sudo apt install ./dist/linux/rustadmin_2.0.5.292_amd64.deb ./dist/linux/rustadmin-greeter-video_2.0.5.292_amd64.deb
sudo systemctl restart rustadmin.service
sudo systemctl restart gdm.service
```

Connect to the greeter, click the account and type the GNOME password in the viewer. Verify that GNOME accepts the password and that RustAdmin can reconnect to the physical desktop. Record what the original viewer does during login to guide the same-window handover work.

On the AMD host, the revision 292 viewer controlled the greeter and signed in to GNOME. The desktop server opened its direct listener at 14:11:57 JST, about one second after GDM opened the user session. The viewer established its new QUIC connection at 14:12:13. The desktop capture and encoder were ready within one second of that connection. The old greeter server is terminated during the switch, leaving the viewer to discover the lost QUIC connection. The observed gap is consistent with the transport's 15-second idle timeout.

Revision 293 sends a retryable close notice to authenticated greeter viewers before switching to the signed-in Wayland desktop. The viewer uses its existing reconnect flow and authenticates to the desktop server. Install the 293 host package alongside the existing 292 companion and restart `rustadmin.service`. Log out once, connect to GDM, then sign in and measure how long the same viewer takes to show the desktop.

Revision 294 also sends a retryable notice when the window manager closes the connected desktop's connection manager during logout. The connection manager's own close and Disconnect controls still end the session without automatic retry. On AMD, check both directions with the same viewer window by logging out from the physical desktop and then signing back in at GDM. [RustDesk #15905](https://github.com/rustdesk/rustdesk/pull/15905)

## Return to the signed-in desktop

On the AMD host, GDM automatic login is enabled. Restarting GDM from SSH starts a new graphical login on the physical seat.

```bash
sudo systemctl restart gdm.service
```

To restore the stock greeter launch path and RustAdmin 288, run these commands over SSH from the repository.

```bash
sudo apt remove rustadmin-greeter-video
sudo apt install --allow-downgrades ./dist/linux/rustadmin_2.0.5.288_amd64.deb
sudo systemctl restart gdm.service
```

Live reconnect timing in both directions on the AMD host still needs verification with revision 294.
