package com.dzekiwolf.blackwoof;

import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

/** JNI entry points of libblackwoof.so. All decisions live in Rust; these only carry input. */
final class Native {
    /** Must match API_VERSION in src/android_bridge.rs. */
    static final int API_VERSION = 11;

    static final boolean SIGNATURE_OK = Platform.verifyOfficialSigner();
    static final boolean LOADED;

    static {
        boolean ok = false;
        if (SIGNATURE_OK) {
            try {
                System.loadLibrary("blackwoof");
                ok = nativeApiVersion() == API_VERSION;
            } catch (UnsatisfiedLinkError e) {
                ok = false;
            }
        }
        LOADED = ok;
    }

    /** Flags returned by nativeClick / nativeCommand / nativeOpenExternal. */
    static final int EFFECT_START_SERVICE = 1;
    static final int EFFECT_REQUEST_PERMISSION = 2;
    static final int EFFECT_OPEN_FILE = 4;

    /** Commands for nativeCommand (src/playback_controller.rs). */
    static final int CMD_PLAY = 1;
    static final int CMD_PAUSE = 2;
    static final int CMD_TOGGLE = 3;
    static final int CMD_NEXT = 4;
    static final int CMD_PREVIOUS = 5;
    static final int CMD_STOP = 6;
    // Read-only command: returns TILE_* instead of EFFECT_*; no audio or scan is started.
    static final int CMD_TILE_STATE = 7;
    static final int CMD_RELEASE_PAUSED = 8;
    static final int TILE_NO_TRACK = 0;
    static final int TILE_READY = 1;
    static final int TILE_PLAYING = 2;
    static final int TILE_PAUSED = 3;

    /** Button ids that Java itself must know (src/ui.rs); all others come from the screen text. */
    static final int ID_BACK = 10;
    static final int ID_CLEAR_SEARCH = 21;
    static final int ID_ITEM_BASE = 1000;

    /** nativeFocus value for "the audio focus request was refused". */
    static final int FOCUS_DENIED = 100;
    static final int FOCUS_GRANTED = 101;

    private Native() {
    }

    // Content providers, fsync and joining the previous audio worker can all block.
    // Keep user commands in order, off the main looper. No idle polling or Activity owner.
    private static final ThreadPoolExecutor CONTROL = new ThreadPoolExecutor(
            0, 1, 15, TimeUnit.SECONDS, new LinkedBlockingQueue<>(),
            task -> new Thread(task, "bw-control"));

    static void control(Runnable command) {
        if (LOADED) CONTROL.execute(command);
    }

    static native int nativeApiVersion();

    /** Once per process, with the private files directory (where the last playback is saved). */
    static native int nativeInit(String filesDir);

    /** A button or list row was pressed; returns EFFECT_* flags. */
    static native int nativeClick(int id);

    /** The whole screen as lines, see src/ui.rs. */
    static native String nativeScreen();

    static native String nativeItem(int index);

    static native int nativeItemCount();

    static native int nativeCommand(int command);

    static native int nativeFocus(int change);

    static native int nativePermissionResult(int granted);

    /** Android opened an audio URI with BLACK WOOF; returns EFFECT_* flags. */
    static native int nativeOpenExternal(String uri);

    /** The service started; Rust pushes the current picture. 0 means: nothing to keep alive. */
    static native int nativeServiceReady();

    /** Clean close: Rust writes down where playback is. */
    static native int nativeSave();

    static native int nativeShutdown();
    static native int nativeSearch(String query);
    static native String nativeProgress();
    static native int nativeSeek(String uri, int fraction);
    static native int nativeTrackDeleted(String uri, String alias);
}
