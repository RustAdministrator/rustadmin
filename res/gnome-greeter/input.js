import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

// Fixed-size little-endian commands shared with greeter/input.rs.
const COMMAND_BYTES = 12;
const COORDINATE_SCALE = 1000000;
const MOVE = 1;
const BUTTON = 2;
const SCROLL = 3;
const KEY = 4;
const TEXT = 5;
const RESET = 6;

Gio._promisify(Gio.InputStream.prototype, 'read_bytes_async');

export function startInput(layoutManager, sessionMode, inputMethod, uid, physicalGreeterSession) {
    const seat = global.stage.get_context().get_backend().get_default_seat();
    const service = new Gio.SocketService();
    const address = Gio.UnixSocketAddress.new_with_type(
        `rustadmin-greeter-input-${uid}`, Gio.UnixSocketAddressType.ABSTRACT);
    service.add_address(address, Gio.SocketType.STREAM, Gio.SocketProtocol.DEFAULT, null);
    let active = false;

    async function receive(connection) {
        const session = await physicalGreeterSession(uid);
        if (!session || !sessionMode.isGreeter)
            return;

        const pointer = seat.create_virtual_device(Clutter.InputDeviceType.POINTER_DEVICE);
        const keyboard = seat.create_virtual_device(Clutter.InputDeviceType.KEYBOARD_DEVICE);
        const buttons = new Set();
        const keys = new Set();
        const pending = new Uint8Array(COMMAND_BYTES);
        const command = new DataView(pending.buffer);
        let remaining = COMMAND_BYTES;

        function reset() {
            const time = GLib.get_monotonic_time();
            for (const button of buttons)
                pointer.notify_button(time, button, Clutter.ButtonState.RELEASED);
            for (const key of keys)
                keyboard.notify_key(time, key, Clutter.KeyState.RELEASED);
            buttons.clear();
            keys.clear();
        }

        function apply() {
            const kind = command.getInt32(0, true);
            const a = command.getInt32(4, true);
            const b = command.getInt32(8, true);
            const time = GLib.get_monotonic_time();
            if (kind === MOVE && a >= 0 && a < COORDINATE_SCALE && b >= 0 && b < COORDINATE_SCALE) {
                const monitor = layoutManager.primaryMonitor;
                if (monitor)
                    pointer.notify_absolute_motion(time, monitor.x + a * monitor.width / COORDINATE_SCALE,
                        monitor.y + b * monitor.height / COORDINATE_SCALE);
            } else if (kind === BUTTON && a >= 1 && a <= 3) {
                if (b === 1 && !buttons.has(a)) {
                    buttons.add(a);
                    pointer.notify_button(time, a, Clutter.ButtonState.PRESSED);
                } else if (b === 0 && buttons.delete(a)) {
                    pointer.notify_button(time, a, Clutter.ButtonState.RELEASED);
                }
            } else if (kind === SCROLL && a >= 0 && a <= 3) {
                pointer.notify_discrete_scroll(time, a, Clutter.ScrollSource.WHEEL);
            } else if (kind === KEY && a > 0 && a <= 0x2ff) {
                if ((b === 1 || b === 2) && !keys.has(a)) {
                    keys.add(a);
                    keyboard.notify_key(time, a, Clutter.KeyState.PRESSED);
                }
                if ((b === 0 || b === 2) && keys.delete(a))
                    keyboard.notify_key(time, a, Clutter.KeyState.RELEASED);
            } else if (kind === TEXT && a > 0 && a <= 0x10ffff && (a < 0xd800 || a > 0xdfff)) {
                inputMethod.commit(String.fromCodePoint(a));
            } else if (kind === RESET) {
                reset();
            }
        }

        try {
            await connection.get_output_stream().write_all_async(
                new Uint8Array([1]), GLib.PRIORITY_DEFAULT, null);
            const input = connection.get_input_stream();
            while (true) {
                const bytes = await input.read_bytes_async(1024, GLib.PRIORITY_DEFAULT, null);
                const data = bytes.get_data();
                if (!data?.length || session !== await physicalGreeterSession(uid) || !sessionMode.isGreeter)
                    return;
                for (let offset = 0; offset < data.length;) {
                    const count = Math.min(remaining, data.length - offset);
                    pending.set(data.subarray(offset, offset + count), COMMAND_BYTES - remaining);
                    remaining -= count;
                    offset += count;
                    if (remaining === 0) {
                        apply();
                        remaining = COMMAND_BYTES;
                    }
                }
            }
        } finally {
            reset();
        }
    }

    service.connect('incoming', (_service, connection) => {
        try {
            if (active || connection.get_socket().get_credentials().get_unix_user() !== 0) {
                connection.close(null);
                return true;
            }
            active = true;
            receive(connection).catch(error => {
                logError(error, 'RustAdmin greeter input');
            }).finally(() => {
                active = false;
                connection.close(null);
            });
        } catch (error) {
            logError(error, 'RustAdmin greeter input peer');
            connection.close(null);
        }
        return true;
    });
    service.start();
    return service;
}
