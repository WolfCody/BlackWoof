package com.dzekiwolf.blackwoof;

import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.service.quicksettings.Tile;
import android.service.quicksettings.TileService;
import android.widget.Toast;
import java.util.concurrent.atomic.AtomicBoolean;

/** A system-owned quick settings button. No timer, library scan or playback on binding. */
public final class PlaybackTile extends TileService {
    private static volatile PlaybackTile listening;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private final AtomicBoolean refreshQueued = new AtomicBoolean();
    private int lastState = -1;

    @Override
    public void onStartListening() {
        super.onStartListening();
        listening = this;
        lastState = -1;
        Platform.init(this);
        if (Native.LOADED) {
            Native.nativeInit(getFilesDir().getAbsolutePath());
        }
        refresh();
    }

    @Override
    public void onStopListening() {
        if (listening == this) {
            listening = null;
        }
        handler.removeCallbacksAndMessages(null);
        refreshQueued.set(false);
        super.onStopListening();
    }

    @Override
    public void onDestroy() {
        if (listening == this) {
            listening = null;
        }
        handler.removeCallbacksAndMessages(null);
        super.onDestroy();
    }

    /** JNI may be on the playback thread. Never call back synchronously. */
    static void playbackChanged() {
        final PlaybackTile tile = listening;
        if (tile != null && tile.refreshQueued.compareAndSet(false, true)) {
            tile.handler.post(new Runnable() {
                @Override
                public void run() {
                    tile.refreshQueued.set(false);
                    if (listening == tile) {
                        tile.refresh();
                    }
                }
            });
        }
    }

    private void refresh() {
        Tile tile = getQsTile();
        if (tile == null) {
            return;
        }
        int state = Native.LOADED
                ? Native.nativeCommand(Native.CMD_TILE_STATE) : Native.TILE_NO_TRACK;
        if (state == lastState) return;
        tile.setState(!Native.LOADED ? Tile.STATE_UNAVAILABLE
                : state == Native.TILE_PLAYING ? Tile.STATE_ACTIVE : Tile.STATE_INACTIVE);
        if (Build.VERSION.SDK_INT >= 29) {
            tile.setSubtitle(getString(state == Native.TILE_PLAYING ? R.string.qs_pause
                    : state == Native.TILE_NO_TRACK ? R.string.qs_no_track : R.string.qs_play));
        }
        tile.updateTile();
        lastState = state;
    }

    @Override
    public void onClick() {
        super.onClick();
        Platform.init(this);
        if (!Native.LOADED) {
            message(this, R.string.qs_cannot_play);
            return;
        }
        Native.nativeInit(getFilesDir().getAbsolutePath());
        if (Native.nativeCommand(Native.CMD_TILE_STATE) == Native.TILE_NO_TRACK) {
            message(this, R.string.qs_no_track);
            refresh();
            return;
        }
        // Android grants a short foreground-service launch allowance to a real tile click.
        // Do not start audio here: PlayerService must first be foreground for Android 15 focus.
        try {
            startForegroundService(new Intent(this, PlayerService.class)
                    .setAction(PlayerService.ACTION_TILE_TOGGLE));
        } catch (RuntimeException e) {
            message(this, R.string.qs_cannot_play);
        }
    }

    static void message(Context context, int resource) {
        Toast.makeText(context.getApplicationContext(), resource, Toast.LENGTH_SHORT).show();
    }
}
