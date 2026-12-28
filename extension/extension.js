import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import St from 'gi://St';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const LIMIT = 16 * 1024 * 1024;
const CLIP = St.ClipboardType.CLIPBOARD;
Gio._promisify(Gio.InputStream.prototype, 'read_bytes_async');
Gio._promisify(Gio.OutputStream.prototype, 'write_all_async');

// Pipe reads can split a frame at any byte, including inside the length field.
async function readExact(input, length, cancel) {
    const result = new Uint8Array(length);
    for (let offset = 0; offset < length;) {
        const bytes = await input.read_bytes_async(length - offset, 0, cancel);
        if (!bytes.get_size())
            throw new Error('LANClip agent closed the pipe');
        result.set(bytes.get_data(), offset);
        offset += bytes.get_size();
    }
    return result;
}

// One instance per enable cycle prevents old callbacks from entering a new session.
class Bridge {
    // Launch without a shell; the endpoint file contains only an IP:port.
    constructor() {
        const dir = GLib.build_filenamev([GLib.get_user_config_dir(), 'lanclip']);
        const [, bytes] = GLib.file_get_contents(`${dir}/endpoint`);
        const endpoint = new TextDecoder().decode(bytes).trim();
        const launcher = new Gio.SubprocessLauncher({flags:
            Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE});
        launcher.set_cwd(dir);
        this.child = launcher.spawnv([`${dir}/lanclip`, 'connect', endpoint]);
        this.cancel = new Gio.Cancellable();
        this.clipboard = St.Clipboard.get_default();
        this.selection = global.display.get_selection();
        this.revision = 0;
        this.signal = this.selection.connect('owner-changed', (_, type, owner) => {
            if (type !== Meta.SelectionType.SELECTION_CLIPBOARD)
                return;
            const revision = ++this.revision;
            if (!owner || this.applying)
                return;
            const types = this.clipboard.get_mimetypes(CLIP);
            if (types.includes('x-kde-passwordManagerHint') || types.includes('text/uri-list'))
                return;
            if (types.includes('image/png')) {
                this.clipboard.get_content(CLIP, 'image/png', (_, data) => {
                    if (data && data.get_size() <= LIMIT)
                        this.queue(revision, 2, data.get_data());
                });
            } else {
                this.clipboard.get_text(CLIP, (_, text) => {
                    if (text)
                        this.queue(revision, 1, new TextEncoder().encode(text));
                });
            }
        });
        this.receive().catch(error => this.stop(error));
    }

    // Ignore late reads and coalesce rapid changes while the pipe is busy.
    queue(revision, kind, data) {
        if (this.cancel.is_cancelled() || revision !== this.revision || !data.length || data.length > LIMIT)
            return;
        this.pending = {kind, data};
        if (!this.writing)
            this.flush().catch(error => this.stop(error));
    }

    // Never overlap asynchronous writes to the same GOutputStream.
    async flush() {
        this.writing = true;
        const output = this.child.get_stdin_pipe();
        while (this.pending) {
            const {kind, data} = this.pending;
            this.pending = null;
            const header = new Uint8Array(5);
            header[0] = kind;
            new DataView(header.buffer).setUint32(1, data.length);
            await output.write_all_async(header, 0, this.cancel);
            await output.write_all_async(data, 0, this.cancel);
        }
        this.writing = false;
    }

    // Mutter emits owner-changed synchronously inside the St setters.
    async receive() {
        const input = this.child.get_stdout_pipe();
        while (!this.cancel.is_cancelled()) {
            const header = await readExact(input, 5, this.cancel);
            const size = new DataView(header.buffer).getUint32(1);
            if (![1, 2].includes(header[0]) || !size || size > LIMIT)
                throw new Error('Invalid LANClip frame');
            const data = await readExact(input, size, this.cancel);
            if (this.cancel.is_cancelled())
                return;
            this.applying = true;
            try {
                if (header[0] === 1)
                    this.clipboard.set_text(CLIP, new TextDecoder().decode(data));
                else
                    this.clipboard.set_content(CLIP, 'image/png', new GLib.Bytes(data));
            } finally {
                this.applying = false;
            }
        }
    }

    // Disabling or locking the shell stops both clipboard access and network I/O.
    stop(error) {
        if (this.cancel.is_cancelled())
            return;
        this.cancel.cancel();
        this.selection.disconnect(this.signal);
        this.child.force_exit();
        if (error)
            console.error(error);
    }
}

// Shell lifecycle owns the bridge, not a background system service.
export default class LANClip extends Extension {
    // Start only in the interactive user session.
    enable() {
        this.bridge = new Bridge();
    }

    // Release all outstanding asynchronous operations on disable.
    disable() {
        this.bridge?.stop();
        this.bridge = null;
    }
}
