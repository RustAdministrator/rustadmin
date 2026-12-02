import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';

const LOGIN1 = 'org.freedesktop.login1';
const SESSION = 'org.freedesktop.login1.Session';
const DBUS_PROPERTIES = 'org.freedesktop.DBus.Properties';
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

export function start(layoutManager, sessionMode) {
    if (!sessionMode.isGreeter || global.backend.is_headless())
        return null;

    const uid = Shell.util_get_uid();
    const service = new Gio.SocketService();
    const address = Gio.UnixSocketAddress.new_with_type(
        `rustadmin-greeter-video-${uid}`, Gio.UnixSocketAddressType.ABSTRACT);
    service.add_address(address, Gio.SocketType.STREAM, Gio.SocketProtocol.DEFAULT, null);
    let busy = false;
    const screenshot = new Shell.Screenshot();

    async function sendFrame(connection) {
        const session = await physicalGreeterSession(uid);
        const monitor = layoutManager.primaryMonitor;
        if (!session || !sessionMode.isGreeter || !monitor)
            return;
        const png = Gio.MemoryOutputStream.new_resizable();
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

    service.connect('incoming', (_service, connection) => {
        try {
            if (busy || connection.get_socket().get_credentials().get_unix_user() !== 0) {
                connection.close(null);
                return true;
            }
            busy = true;
            sendFrame(connection).catch(error => {
                logError(error, 'RustAdmin greeter frame');
            }).finally(() => {
                busy = false;
                connection.close(null);
            });
        } catch (error) {
            logError(error, 'RustAdmin greeter peer');
            connection.close(null);
        }
        return true;
    });
    service.start();
    return service;
}
