// GNOME 46 saves a PrtScr capture on the compositor's main thread: it creates and
// writes the PNG, then rewrites recently-used.xbel with an fsync. Every wait for
// the disk freezes the whole desktop (measured on a busy ext4 disk: up to 0.3 s for the
// PNG, up to 9.5 s for the fsync). This replaces only that step: same window,
// same file name, clipboard, sound and notification, but the PNG is written by
// GIO's worker thread. Screenshots are not added to the "Recent" list.
import Cogl from 'gi://Cogl';
import GdkPixbuf from 'gi://GdkPixbuf';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Shell from 'gi://Shell';
import St from 'gi://St';
import Gettext from 'gettext';

import {Extension, InjectionManager} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import {ScreenshotUI} from 'resource:///org/gnome/shell/ui/screenshot.js';

const _ = text => Gettext.dgettext('gnome-shell', text);
const THUMBNAIL = 256;

/** Calls object[name + '_async'](...args) without promisifying the prototype for the whole shell. */
function later(object, name, ...args) {
    return new Promise((resolve, reject) => {
        object[`${name}_async`](...args, GLib.PRIORITY_DEFAULT, null, (source, result) => {
            try {
                resolve(source[`${name}_finish`](result));
            } catch (error) {
                reject(error);
            }
        });
    });
}

async function createFile(dir, name) {
    for (let i = 0; ; i++) {
        const file = dir.get_child(`${name}${i ? `-${i}` : ''}.png`);
        try {
            return [file, await later(file, 'create', Gio.FileCreateFlags.NONE)];
        } catch (error) {
            if (error.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.NOT_FOUND) && i === 0) {
                dir.make_directory_with_parents(null);
                i--;
            } else if (!error.matches(Gio.IOErrorEnum, Gio.IOErrorEnum.EXISTS)) {
                throw error;
            }
        }
    }
}

async function save(bytes, time) {
    const pictures = GLib.get_user_special_dir(GLib.UserDirectory.DIRECTORY_PICTURES) || GLib.get_home_dir();
    const dir = Gio.File.new_for_path(GLib.build_filenamev([pictures, _('Screenshots')]));
    const [file, stream] = await createFile(dir, _('Screenshot from %s').format(time.format('%Y-%m-%d %H-%M-%S')));
    try {
        // GBytes keep their memory alive during the asynchronous write, a plain array may not.
        for (let rest = bytes; rest.get_size() > 0;) {
            const written = await later(stream, 'write_bytes', rest);
            rest = rest.new_from_bytes(written, rest.get_size() - written);
        }
    } finally {
        await later(stream, 'close');
    }
    return file;
}

function notify(pixbuf, time, file) {
    // A full-size picture would be uploaded to the GPU only to be shown as an icon.
    const scale = Math.min(1, THUMBNAIL / Math.max(pixbuf.width, pixbuf.height));
    const [width, height] = [pixbuf.width, pixbuf.height].map(size => Math.max(1, Math.round(size * scale)));
    const small = pixbuf.scale_simple(width, height, GdkPixbuf.InterpType.BILINEAR);
    const gicon = St.ImageContent.new_with_preferred_size(width, height);
    gicon.set_bytes(small.read_pixel_bytes(),
        small.has_alpha ? Cogl.PixelFormat.RGBA_8888 : Cogl.PixelFormat.RGB_888,
        width, height, small.rowstride);

    const source = new MessageTray.Source({
        title: _('Screenshot'),
        iconName: 'screenshot-recorded-symbolic',
    });
    const notification = new MessageTray.Notification({
        source,
        title: _('Screenshot captured'),
        body: _('You can paste the image from the clipboard.'),
        datetime: time,
        gicon,
        isTransient: true,
    });
    if (file) {
        const context = () => global.create_app_launch_context(0, -1);
        notification.addAction(_('Show in Files'), () => {
            Gio.app_info_get_default_for_type('inode/directory', false)?.launch([file], context());
        });
        notification.connect('activated', () => {
            try {
                Gio.app_info_launch_default_for_uri(file.get_uri(), context());
            } catch (error) {
                logError(error, 'Error opening screenshot');
            }
        });
    }
    Main.messageTray.add(source);
    source.addNotification(notification);
}

async function capture(texture, geometry, scale, cursor) {
    const output = Gio.MemoryOutputStream.new_resizable();
    const [x, y, w, h] = geometry ?? [0, 0, -1, -1];
    global.display.get_sound_player().play_from_theme('screen-capture', _('Screenshot taken'), null);
    // Encodes the PNG in a worker thread; GNOME's screenshot.js has promisified it.
    const pixbuf = await Shell.Screenshot.composite_to_stream(texture, x, y, w, h, scale,
        cursor.texture, cursor.x, cursor.y, cursor.scale, output);
    output.close(null);
    const bytes = output.steal_as_bytes();
    const time = GLib.DateTime.new_now_local();

    // First the clipboard, in case saving fails.
    St.Clipboard.get_default().set_content(St.ClipboardType.CLIPBOARD, 'image/png', bytes);
    const keep = !new Gio.Settings({schema_id: 'org.gnome.desktop.lockdown'}).get_boolean('disable-save-to-disk');
    let file = null;
    if (keep) {
        try {
            file = await save(bytes, time);
        } catch (error) {
            logError(error, 'Error saving screenshot');
        }
    }
    notify(pixbuf, time, file);
    return file;
}

/** ScreenshotUI._saveScreenshot of GNOME 46, with the capture() above. */
async function saveScreenshot() {
    let content, geometry = null, scale, cursor;
    if (this._selectionButton.checked || this._screenButton.checked) {
        content = this._stageScreenshot.get_content();
        geometry = this._getSelectedGeometry(true);
        scale = this._scale;
        cursor = {texture: this._cursor.content?.get_texture(), x: this._cursor.x * scale, y: this._cursor.y * scale};
    } else if (this._windowButton.checked) {
        const window = this._windowSelectors.flatMap(selector => selector.windows()).find(win => win.checked);
        content = window?.windowContent;
        if (!content)
            return;
        scale = window.bufferScale;
        cursor = {texture: window.getCursorTexture()?.get_texture(), x: window.cursorPoint.x * scale, y: window.cursorPoint.y * scale};
    }
    if (!content)
        return;
    cursor.texture = this._cursor.visible ? cursor.texture ?? null : null;
    cursor.scale = this._cursorScale;
    try {
        const file = await capture(content.get_texture(), geometry, scale, cursor);
        if (file)
            this.emit('screenshot-taken', file);
    } catch (error) {
        logError(error, 'Error capturing screenshot');
    }
}

export default class FastScreenshot extends Extension {
    enable() {
        this._injections = new InjectionManager();
        this._injections.overrideMethod(ScreenshotUI.prototype, '_saveScreenshot', () => saveScreenshot);
    }

    disable() {
        this._injections.clear();
        this._injections = null;
    }
}
