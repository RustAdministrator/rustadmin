# Wayland host support

## What worked on the AMD host

On 2026-12-01, RustAdmin 2.0.5.284 reconnected to the physical GNOME desktop after several reboots on Ubuntu 26.04.1, GNOME Shell 50.1. The user's GNOME session started automatically on `seat0`. The desktop portal remembered the approved screen, an EK1080T4KV2 on `DP-1`. RustAdmin could then reconnect with RDP disconnected. This covers one monitor and a logged-in desktop.

GNOME Remote Login on port 3389 created a separate session with a virtual display. Its desktop could not show a picker belonging to the physical session. GNOME Desktop Sharing on port 3390 on this host shared the existing desktop and allowed the initial approval there. The desktop-sharing credentials and port are configured by GNOME.

## Findings at revision 284

| Area | Behavior and remaining work |
| --- | --- |
| Home-screen warning | The “experimental” warning dates to 2022 (`3c584a7c0`). Flutter and Sciter select it from the session type. It does not check the portal version, the saved screen selection or whether capture works. [Flutter home](../flutter/lib/desktop/pages/desktop_home_page.dart) · [Sciter home](../src/ui/index.tis) |
| Greeter and unattended access | The host explicitly rejects capture of a Wayland login screen. Ubuntu logged its GDM Wayland greeter as `gdm-greeter`. The account check at this revision recognized only `gdm` and `sddm`, which allowed the service to treat the greeter as a desktop. On a machine with both local and remote sessions this could send the capture request to the wrong session. The headless desktop manager starts Xorg. [Login checks](../src/server/connection.rs) · [Desktop manager](../src/platform/linux_desktop_manager.rs) |
| Permission after reboot | With the service running, RustAdmin uses the ScreenCast portal and injects input through `uinput`. ScreenCast v4+ accepts a restore token and `persist_mode=2`. The desktop can ask again if the grant is revoked or the selected source disappears. Without the service, RustAdmin uses the RemoteDesktop portal, requests one source and does not request persistence. The AMD host exposed ScreenCast v5 and RemoteDesktop v2. For the latter, persistence belongs in `SelectDevices`. [Capture implementation](../libs/scrap/src/wayland/pipewire.rs) · [ScreenCast specification](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) · [RemoteDesktop specification](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.RemoteDesktop.html#session-persistence) |
| Monitor selection and layout | The service can request multiple monitors and keeps one capturer per approved display. Some comments still describe the old single-capturer design. Live hot-plug and layout checks skip Wayland. Resolution changes use XRandR. Missing logical sizes and similar monitors make mixed-scale layouts and coordinate matching worth testing. [Capturer lookup](../src/server/wayland.rs) · [Display changes](../src/server/display_service.rs) · [Resolution control](../src/platform/linux.rs) |
| Clipboard and keyboard | The native clipboard listener needs `zwlr_data_control_manager_v1`. GNOME on this host lacked it, so RustAdmin used its X11/XWayland fallback. Some translated text input replaces the clipboard, waits 50 ms and sends Shift+Insert. The previous clipboard contents are lost on that path. The viewer hides legacy keyboard mode for a Wayland host because of dead-key handling. [Clipboard](../src/clipboard.rs) · [Input](../src/server/input_service.rs) |
| Cursor and overlays | The viewer hides Show Remote Cursor, Follow Remote Cursor and Follow Remote Window for a Wayland host. A Linux viewer running on Wayland also disables relative mouse mode. The Linux whiteboard and Show My Cursor overlay depend on XWayland in a Wayland session. [Toolbar](../flutter/lib/common/widgets/toolbar.dart) · [Overlay](../src/whiteboard/linux.rs) |
| Capture performance | The GStreamer capture pipeline enables `always-copy`, uses `videoconvert` and maps frames into CPU memory. A zero-copy capture path and its performance on AMD remain unverified. [PipeWire recorder](../libs/scrap/src/wayland/pipewire.rs) |
| Capture diagnostics and recovery | An empty capturer cache immediately tells the viewer to select a screen, even while RustAdmin is restoring a grant. Cancellation, an unanswered picker and other portal failures can all produce the same PipeWire upgrade advice. One D-Bus reply timeout exits the host process. For a stalled stream, the video service avoids automatic capture resets that could repeatedly prompt the user. Debug logging of complete portal replies can include restore tokens. [Portal requests](../libs/scrap/src/wayland/pipewire.rs) · [Error mapping](../src/server/wayland.rs) · [Video service](../src/server/video_service.rs) |

## Changes since the investigation

- Shared library revision 073 recognizes Ubuntu's `gdm-greeter` account. This lets the existing session-selection and login-screen checks identify that Wayland greeter.
- The desktop UI change (`f3d92aa81`) explains first approval and remembered screen selection in both desktop interfaces. While the portal starts, the viewer asks for action only if the desktop displays a picker.
- Capture error handling (`da51cd418`) reports cancellation, an unanswered permission request and a D-Bus reply timeout separately. A reply timeout returns to the connection handler, and a failed recorder leaves the capturer cache available for retry. Portal reply logs omit the payload containing the restore token.
- Revision 294 runs portal initialization and cleanup on blocking threads. If a saved restore token opens capture within three seconds, the viewer skips the screen-selection hint. Without a saved token the hint appears immediately. [RustDesk #16542](https://github.com/rustdesk/rustdesk/pull/16542) · [RustDesk #17319](https://github.com/rustdesk/rustdesk/pull/17319)
- Revision 294 keeps a portal stream whose origin falls outside the monitor list, such as a full-workspace stream, and reaps XRandR processes after resolution changes. [RustDesk #17073](https://github.com/rustdesk/rustdesk/pull/17073) · [RustDesk #17213](https://github.com/rustdesk/rustdesk/pull/17213)

Client revision 287 includes both Wayland changes and the Android reconnect changes from GitHub revision 285.

On a private D-Bus session, one capture process handled cancellation, a portal failure, method timeouts during session creation and source/device selection, an empty stream list and an unanswered request lasting 180 seconds. The same process then enumerated one display from a simulated successful portal reply. This exercised the capture request and retry paths. The physical GNOME reboot result above was measured on revision 284.

## Physical monitor selection through DRM

Linux revision 297 can build upstream's DRM capture backend into the installed Debian package. In this mode the system service exports read-only DMA-BUFs for the active physical Wayland desktop. The desktop server converts them and sends the compositor's monitor names and positions through RustAdmin's existing display list. Select the monitor in the viewer's Display menu. Keyboard and pointer events use the existing Wayland input service. [RustDesk DRM capture](https://github.com/rustdesk/rustdesk/pull/15420) · [libdrmtap packet API](https://github.com/rustdesk-org/libdrmtap/blob/12600215d37ae66417a8dcef1e56c01ccf2933ac/include/drmtap.h)

Build with `scripts/build_linux.sh --deb --drm`. The build uses Meson or `uvx`, Ninja, and the development packages for DRM, EGL and GLES. The resulting host package includes libdrmtap and uses the portal by default.

Install the DRM-enabled host package. From SSH, run `sudo systemctl edit rustadmin.service` and add this drop-in.

```ini
[Service]
Environment=RUSTADMIN_ALLOW_DRM_CAPTURE=1
```

Run `sudo systemctl restart rustadmin.service`, then reconnect to the logged-in Wayland desktop from the viewer. The host log should report `Using DRM for … physical Wayland display(s)`. On the AMD host, verify that the viewer shows a live frame from DP-1 and that its keyboard and mouse work. With more monitors attached, switch between them using Display and verify that input follows the selected monitor.

To return to portal capture on the desktop, remove the environment entry and restart the RustAdmin service. DRM desktop capture is scoped to the active, unlocked Wayland user session on seat0. Revision 308 also uses DRM for an authenticated connection to the active physical Wayland greeter. [Greeter capture and test steps](WAYLAND_GREETER_VIDEO.md#drm-capture-in-210308)

On the AMD host, a render-only test imported and composed two buffers allocated by the AMDGPU driver and verified the resulting pixels. The upstream layer test's EGL imports of synthetic `udmabuf` buffers fail on this host with `EGL_BAD_ALLOC`.

On 2026-12-04, the installed 2.1.0.297 service captured the physical DP-1 output on Plasma Wayland at 2560×1600. The host log recorded continuous DRM capture and delivery to a connected viewer at its 10 fps target, with zero invalid captures and zero frame wait timeouts in the checked intervals. Viewer-side rendering and input still need confirmation.

## Physical Wayland login screen on GNOME 50

On the AMD host, the installed GNOME Shell 50.1 code enables screencasting in user mode. Both the GDM greeter and the unlock dialog inherit the restrictive default. On a physical display, Shell tells Mutter to inhibit remote access in those modes. Mutter closes active capture sessions and rejects new ones while inhibited. This is consistent with the last frame observed during the lock test. [GNOME Shell session modes](https://github.com/GNOME/gnome-shell/blob/50.1/js/ui/sessionMode.js#L21-L89) · [Shell remote-access policy](https://github.com/GNOME/gnome-shell/blob/50.1/js/ui/main.js#L138-L148) · [Mutter session manager](https://github.com/GNOME/mutter/blob/50.1/src/backends/meta-dbus-session-manager.c#L490-L511)

RustAdmin 287 recognizes the Wayland greeter and returns the login-screen error before starting desktop capture. Removing that check would still leave capture inhibited. GNOME Remote Login can present a separate headless GDM greeter over RDP. That session has its own display and a handover into the remote user's session. [RustAdmin login handler](../src/server/connection.rs) · [GNOME Remote Login design](https://blogs.gnome.org/joantolo/2025/12/23/remote-login-design/)

For native RustAdmin support, the missing interface is an administrator-authorized way to share the physical greeter with an authenticated viewer. The first acceptance test is a live frame from the monitor on `seat0` after logout, with no graphical user logged in. Subsequent tests must cover keyboard and pointer input handled by GDM, followed by transfer of the viewer connection to the new physical user session after successful login. These are proposed integration milestones.

The GNOME Shell loader on the AMD host ignores external session mode files whose names already exist. Its `gdm` mode is built in, so a `gdm.json` file cannot enable physical greeter capture. The compositor needs a supported authorization path before RustAdmin can request the greeter's display. [GNOME Shell mode loader](https://github.com/GNOME/gnome-shell/blob/50.1/js/ui/sessionMode.js#L104-L134)

Revision 291 delivered live video from the physical GNOME greeter on the AMD host's `DP-1`, using the optional 290 companion. The viewer showed the login screen and its advancing clock after logout. [Greeter video trial and rollback](WAYLAND_GREETER_VIDEO.md)

Development and testing use the AMD host directly, with SSH available across graphical session changes. On 2026-12-02, logind reported a locked Wayland user session on `seat0`, GNOME reported an active screen lock, and the kernel reported `DP-1` connected. From the desktop user's bus, Mutter rejected an empty `org.gnome.Mutter.ScreenCast.CreateSession` request with `Session creation inhibited`, before monitor selection or streaming. Both SSH and the RustAdmin service remained active. This probe tested capture availability during lock. The GDM logout observation is recorded separately below.

After `sudo loginctl unlock-session 12`, the user confirmed RustAdmin access recovered. Logind still showed the same session on `seat0` with `LockedHint=no`, and Mutter accepted a new capture session request. Use the current `ActiveSession` from `loginctl show-seat seat0` if the host has since started a new session.

### Desktop lock recovery in revision 288

The installed host watches for the ScreenCast portal's `Closed` signal for the active session. A fresh connection while the physical Wayland session is locked gets an unlock message. An existing Flutter viewer on revision 288 covers its stale frame with a pause message. After unlock, the host tries once to recreate capture with the existing restore token. The viewer dismisses the message when it receives the first keyframe of the new stream. If sharing stops while the desktop is unlocked, the viewer asks for a new connection. [Portal session lifecycle](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Session.html#closed)

The lock and unlock test passed on the AMD host on 2026-12-02. The viewer showed the lock warning and resumed in the same connection after SSH unlock. The video service stopped at 18:49:38 JST, restarted at 18:49:49 and sent fresh frames. The host log shows no new connection authorization during that interval.

On the AMD host, test revision 288 with one viewer and an SSH terminal open. Leave the desktop stationary first, then lock the physical session and check that the existing viewer shows the pause message. Use the current `seat0` session ID for `sudo loginctl unlock-session <id>`. Keep the same viewer open and check for live frames from `DP-1` after unlock. Run logout separately when testing the GDM greeter.

## Verification on a physical GNOME desktop

| Scenario | What to check |
| --- | --- |
| First connection | With a logged-in physical desktop and no previous grant, the picker appears on that desktop. Approving its monitor gives the viewer the same screen. |
| Saved selection | Disconnect RDP, reboot into the same GNOME account and connect directly from RustAdmin. Record whether another approval is required. This passed on the AMD host. |
| Logout to the greeter | Confirmed on the AMD host with revision 287. Logging out disconnected the viewer. SSH showed an active Wayland `gdm-greeter` session on `seat0` and an active RustAdmin service. The viewer reported that the Wayland login screen is unsupported. |
| Recover after logout | Confirmed on the same host with GDM automatic login enabled. Running `sudo systemctl restart gdm.service` from SSH started a new GNOME Wayland user session on the physical `seat0` in the same boot. RustAdmin access recovered. |
| Lock an existing desktop | Confirmed on the AMD host with revision 288. Lock showed a warning in the existing viewer. SSH unlock restored live video in that viewer without reconnecting. |
| Cancellation and timeout | Cancel a picker, then repeat and let it expire. Check the viewer message, the host process and a subsequent successful attempt. Also test a D-Bus method timeout separately from an unanswered picker. |
| Two monitors | Approve both, switch between them and check pointer alignment at different scales. Unplug one during capture and record whether reconnecting refreshes the layout. |
| Service-less installation | Test fresh approval and reconnection separately. Record the RemoteDesktop portal version and whether the desktop asks again. |

Use `loginctl show-seat seat0 -p ActiveSession` and then `loginctl show-session <id> -p Name -p Class -p Type -p Seat` over SSH to identify the physical session. For a capture failure, record which session owned the picker and whether the host was using the installed service. Omit restore tokens from shared logs.

An [optional VM setup guide](WAYLAND_TEST_VM.md) is available for reproducing the greeter on a separate installation.
