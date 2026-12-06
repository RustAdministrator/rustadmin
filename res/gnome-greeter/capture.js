import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import {startInput} from './input.js';

const LOGIN1 = 'org.freedesktop.login1';
const SESSION = 'org.freedesktop.login1.Session';
const DBUS_PROPERTIES = 'org.freedesktop.DBus.Properties';
const DISPLAY_CONFIG = 'org.gnome.Mutter.DisplayConfig';
const DISPLAY_CONFIG_PATH = '/org/gnome/Mutter/DisplayConfig';
const MAX_PNG_BYTES = 32 * 1024 * 1024;

Gio._promisify(Gio.DBusConnection.prototype, 'call');
Gio._promisify(Gio.OutputStream.prototype, 'write_all_async');

async function getProperty(path, iface, property) {
    const result = await Gio.DBus.system.call(
        LOGIN1, path, DBUS_PROPERTIES, 'Get',
        new GLib.Variant('(ss)', [iface, property]), new GLib.VariantType('(v)'),
        Gio.DBusCallFlags.NO_AUTO_START, 1000, null);
    return result.get_child_value(0).get_variant().deepUnpack();
}

async function physicalGreeterSession(uid) {
    const [id, path] = await getProperty(
        '/org/freedesktop/login1/seat/seat0', 'org.freedesktop.login1.Seat', 'ActiveSession');
    if (!id)
        return null;
    const [user, sessionClass, type, remote] = await Promise.all([
        getProperty(path, SESSION, 'User'),
        getProperty(path, SESSION, 'Class'),
        getProperty(path, SESSION, 'Type'),
        getProperty(path, SESSION, 'Remote'),
    ]);
    if (user[0] !== uid || sessionClass !== 'greeter' || type !== 'wayland' || remote)
        return null;
    return id;
}

export function start(layoutManager, sessionMode, screenShield, inputMethod) {
    if (!sessionMode.isGreeter || global.backend.is_headless())
        return null;

    const uid = Shell.util_get_uid();
    let powerSaveAvailable = true;
    const screenshot = new Shell.Screenshot();

    async function wakeDisplay() {
        // The greeter stays locked. This dismisses the idle lightbox before capture.
        const wasBlanked = screenShield?.active && screenShield.locked;
        if (wasBlanked)
            screenShield._wakeUpScreen();

        let powerWasOff = false;
        if (powerSaveAvailable) {
            try {
                const state = await Gio.DBus.session.call(
                    DISPLAY_CONFIG, DISPLAY_CONFIG_PATH, DBUS_PROPERTIES, 'Get',
                    new GLib.Variant('(ss)', [DISPLAY_CONFIG, 'PowerSaveMode']),
                    new GLib.VariantType('(v)'), Gio.DBusCallFlags.NO_AUTO_START, 1000, null);
                if (state.get_child_value(0).get_variant().get_int32() > 0) {
                    await Gio.DBus.session.call(
                        DISPLAY_CONFIG, DISPLAY_CONFIG_PATH, DBUS_PROPERTIES, 'Set',
                        new GLib.Variant('(ssv)', [DISPLAY_CONFIG, 'PowerSaveMode', new GLib.Variant('i', 0)]),
                        null, Gio.DBusCallFlags.NO_AUTO_START, 1000, null);
                    powerWasOff = true;
                }
            } catch (error) {
                powerSaveAvailable = false;
                logError(error, 'RustAdmin greeter display wake');
            }
        }
        if (wasBlanked || powerWasOff)
            await new Promise(resolve => GLib.timeout_add_once(GLib.PRIORITY_DEFAULT, 250, resolve));
        return powerSaveAvailable;
    }

    async function sendWake(connection) {
        const session = await physicalGreeterSession(uid);
        if (!session || !sessionMode.isGreeter || !await wakeDisplay() ||
            session !== await physicalGreeterSession(uid) || !sessionMode.isGreeter)
            return;
        await connection.get_output_stream().write_all_async(
            new Uint8Array([1]), GLib.PRIORITY_DEFAULT, null);
    }

    async function sendFrame(connection) {
        const session = await physicalGreeterSession(uid);
        if (!session || !sessionMode.isGreeter)
            return;
        await wakeDisplay();
        const monitor = layoutManager.primaryMonitor;
        if (!monitor)
            return;
        const png = Gio.MemoryOutputStream.new_resizable();
        if (layoutManager.monitors.length === 1)
            await screenshot.screenshot(true, png);
        else
            await screenshot.screenshot_area(monitor.x, monitor.y, monitor.width, monitor.height, png);
        png.close(null);
        const bytes = png.steal_as_bytes();
        if (bytes.get_size() > MAX_PNG_BYTES ||
            session !== await physicalGreeterSession(uid) || !sessionMode.isGreeter)
            return;
        const cancel = new Gio.Cancellable();
        const timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 2000, () => {
            cancel.cancel();
            return GLib.SOURCE_CONTINUE;
        });
        try {
            await connection.get_output_stream().write_all_async(
                bytes.get_data(), GLib.PRIORITY_DEFAULT, cancel);
        } finally {
            GLib.Source.remove(timer);
        }
    }

    function listen(channel, handle) {
        const service = new Gio.SocketService();
        const address = Gio.UnixSocketAddress.new_with_type(
            `rustadmin-greeter-${channel}-${uid}`, Gio.UnixSocketAddressType.ABSTRACT);
        service.add_address(address, Gio.SocketType.STREAM, Gio.SocketProtocol.DEFAULT, null);
        let busy = false;
        service.connect('incoming', (_service, connection) => {
            try {
                if (busy || connection.get_socket().get_credentials().get_unix_user() !== 0) {
                    connection.close(null);
                    return true;
                }
                busy = true;
                handle(connection).catch(error => {
                    logError(error, `RustAdmin greeter ${channel}`);
                }).finally(() => {
                    busy = false;
                    connection.close(null);
                });
            } catch (error) {
                logError(error, `RustAdmin greeter ${channel} peer`);
                connection.close(null);
            }
            return true;
        });
        service.start();
        return service;
    }

    const services = [listen('video', sendFrame)];
    try {
        services.push(listen('wake', sendWake));
    } catch (error) {
        logError(error, 'RustAdmin greeter wake startup');
    }
    try {
        services.push(startInput(layoutManager, sessionMode, inputMethod, uid, physicalGreeterSession));
    } catch (error) {
        logError(error, 'RustAdmin greeter input startup');
    }
    return services;
}
