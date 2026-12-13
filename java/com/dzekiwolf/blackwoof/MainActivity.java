package com.dzekiwolf.blackwoof;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.DialogInterface;
import android.widget.EditText;
import android.widget.SeekBar;
import android.content.res.ColorStateList;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.graphics.Typeface;
import android.net.Uri;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.View;
import android.view.ViewGroup;
import android.widget.AdapterView;
import android.widget.BaseAdapter;
import android.widget.LinearLayout;
import android.widget.ListView;
import android.widget.TextView;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * A thin renderer. Rust composes the whole text screen (src/ui.rs) and decides what every
 * press means; this class draws the lines it is given, forwards presses, and runs the few
 * things only an Activity can do (permission dialog, starting the service).
 *
 * Black window, plain text, no animation. Full rendering is event-driven; only the progress
 * widget gets a one-second update while the player is visible and playback is active.
 */
public final class MainActivity extends Activity {
    private static final int REQUEST_AUDIO = 1;
    private static final int GRAY = 0xFFB0B0B0;
    private static final int RED = 0xFFFF3B30;

    private static volatile MainActivity current;

    private LinearLayout host;
    private ListView list;
    private boolean onLibrary;
    private String lastScreen;
    private String screenKey = "";
    private final Handler uiHandler = new Handler(Looper.getMainLooper());
    private final AtomicBoolean renderQueued = new AtomicBoolean();
    private SeekBar progressBar;
    private TextView progressTime;
    private String progressUri = "";
    private String dragUri = "";
    private boolean dragging;
    private final Runnable progressTick = new Runnable() {
        @Override public void run() { refreshProgress(); }
    };

    /** Called from Rust (through JNI) when what the screen shows has changed. */
    static void onUiChanged() {
        PlaybackTile.playbackChanged();
        final MainActivity activity = current;
        if (activity != null && activity.renderQueued.compareAndSet(false, true)) {
            // Always post: several Rust events may arrive in a single UI turn.
            activity.uiHandler.post(new Runnable() {
                @Override
                public void run() {
                    activity.renderQueued.set(false);
                    if (current == activity) {
                        activity.render();
                    }
                }
            });
        }
    }

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        Platform.init(this);
        if (Native.LOADED) {
            Native.nativeInit(getFilesDir().getAbsolutePath());
        }

        LinearLayout outer = new LinearLayout(this);
        outer.setBackgroundColor(Color.BLACK);
        outer.setFitsSystemWindows(true);
        host = new LinearLayout(this);
        host.setOrientation(LinearLayout.VERTICAL);
        int pad = dp(16);
        host.setPadding(pad, pad, pad, pad);
        outer.addView(host, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        setContentView(outer);

        if (savedInstanceState == null) {
            handleIntent(getIntent());
        }
        render();
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleIntent(intent);
    }

    @Override
    protected void onResume() {
        super.onResume();
        current = this;
        render();
    }

    @Override
    protected void onPause() {
        if (current == this) {
            current = null;
        }
        uiHandler.removeCallbacks(progressTick);
        dragging = false;
        super.onPause();
    }

    @Override
    public void onBackPressed() {
        if (onLibrary && Native.LOADED) {
            apply(Native.nativeClick(Native.ID_BACK));
        } else {
            super.onBackPressed();
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQUEST_AUDIO && Native.LOADED) {
            boolean granted = grantResults.length > 0
                    && grantResults[0] == PackageManager.PERMISSION_GRANTED;
            Native.nativePermissionResult(granted ? 1 : 0);
        }
    }

    /** Android opened an audio file with BLACK WOOF: hand the URI to Rust, never to another app. */
    private void handleIntent(Intent intent) {
        if (intent == null || !Native.LOADED || !Intent.ACTION_VIEW.equals(intent.getAction())) {
            return;
        }
        Uri uri = intent.getData();
        if (uri == null || !"content".equals(uri.getScheme())) {
            return;
        }
        try {
            getContentResolver().takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } catch (Exception e) {
            // Not every provider offers a lasting grant; the file may then not reopen later.
        }
        apply(Native.nativeOpenExternal(uri.toString()));
    }

    private void click(int id) {
        if (Native.LOADED) {
            apply(Native.nativeClick(id));
        }
    }

    /** Things only an Activity can do, as Rust asked. */
    private void apply(int effects) {
        if ((effects & Native.EFFECT_START_SERVICE) != 0) {
            startPlaybackService();
        }
        if ((effects & Native.EFFECT_REQUEST_PERMISSION) != 0) {
            requestPermissions(new String[] { Platform.audioPermission() }, REQUEST_AUDIO);
        }
    }

    /**
     * Starts the foreground service from a user action while this Activity is visible (the
     * Android 15/17 rule). The service ends itself when Rust says playback is over, and leaving
     * this screen does not stop the music.
     */
    private void startPlaybackService() {
        try {
            startForegroundService(new Intent(this, PlayerService.class));
        } catch (RuntimeException e) {
            // Playback continues without the service; Android may limit it in the background.
        }
    }

    private void render() {
        String screen = Native.LOADED ? Native.nativeScreen() : null;
        if (screen == null) {
            screen = "S|gray\nT|BLACK WOOF\nT|Audio engine is not loaded";
        }
        // The Rust snapshot already carries the count and screen identity. Keep the
        // existing views if the header is unchanged, but refresh visible row content.
        if (screen.equals(lastScreen)) {
            if (list != null) {
                ((BaseAdapter) list.getAdapter()).notifyDataSetChanged();
            }
            refreshProgress();
            return;
        }
        String[] lines = screen.split("\n");
        int color = GRAY;
        String nextKey = "";
        onLibrary = false;
        for (String line : lines) {
            if (line.startsWith("S|")) {
                color = line.endsWith("red") ? RED : GRAY;
            } else if (line.startsWith("K|")) {
                onLibrary = line.endsWith("library");
            } else if (line.startsWith("V|")) {
                nextKey = line.substring(2);
            }
        }
        int first = 0;
        int top = 0;
        if (list != null && !nextKey.isEmpty() && nextKey.equals(screenKey)) {
            first = list.getFirstVisiblePosition();
            View row = list.getChildAt(0);
            top = row == null ? 0 : row.getTop();
        }
        lastScreen = screen;
        screenKey = nextKey;
        uiHandler.removeCallbacks(progressTick);
        progressBar = null;
        progressTime = null;
        dragging = false;
        host.removeAllViews();
        list = null;
        for (String line : lines) {
            if (line.startsWith("T|")) {
                host.addView(label(line.substring(2), color));
            } else if (line.startsWith("B|")) {
                String[] parts = line.split("\\|", 3);
                if (parts.length == 3) {
                    host.addView(button(parts[2], id(parts[1]), color));
                }
            } else if (line.startsWith("H|")) {
                String[] parts = line.split("\\|");
                LinearLayout row = new LinearLayout(this);
                row.setOrientation(LinearLayout.HORIZONTAL);
                for (int i = 1; i + 1 < parts.length; i += 2) {
                    row.addView(button(parts[i + 1], id(parts[i]), color),
                            new LinearLayout.LayoutParams(
                                    0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
                }
                host.addView(row);
            } else if (line.startsWith("Q|")) {
                final String caption = line.substring(2);
                TextView search = label("[ " + caption + " ]", color);
                search.setMinHeight(dp(48));
                search.setGravity(Gravity.CENTER_VERTICAL);
                search.setOnClickListener(new View.OnClickListener() {
                    @Override public void onClick(View view) { openSearch(caption); }
                });
                host.addView(search);
            } else if (line.startsWith("P|")) {
                addProgress(color);
            } else if (line.startsWith("LIST|")) {
                list = new ListView(this);
                list.setDivider(null);
                int count = Math.max(0, id(line.substring(5)));
                list.setAdapter(new Rows(color, count));
                list.setOnItemClickListener(new AdapterView.OnItemClickListener() {
                    @Override
                    public void onItemClick(AdapterView<?> parent, View view, int position, long rowId) {
                        click(Native.ID_ITEM_BASE + position);
                    }
                });
                host.addView(list, new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));
                if (count > 0) {
                    list.setSelectionFromTop(Math.min(first, count - 1), top);
                }
            }
        }
        refreshProgress();
    }

    private void openSearch(String caption) {
        final EditText field = new EditText(this);
        field.setSingleLine(true);
        field.setHint(caption);
        field.setTextColor(GRAY);
        field.setHintTextColor(GRAY);
        field.setTypeface(Typeface.MONOSPACE);
        AlertDialog dialog = new AlertDialog.Builder(this, android.R.style.Theme_Material_Dialog_Alert)
                .setTitle(caption).setView(field)
                .setPositiveButton(android.R.string.ok, new DialogInterface.OnClickListener() {
                    @Override public void onClick(DialogInterface d, int which) {
                        if (Native.LOADED) Native.nativeSearch(field.getText().toString());
                    }
                }).setNegativeButton(android.R.string.cancel, null).create();
        dialog.show();
    }

    private void addProgress(int color) {
        progressBar = new SeekBar(this);
        progressBar.setMax(1000);
        ColorStateList tint = ColorStateList.valueOf(color);
        progressBar.setProgressTintList(tint);
        progressBar.setThumbTintList(tint);
        progressTime = label("", color);
        host.addView(progressBar);
        host.addView(progressTime);
        progressBar.setOnSeekBarChangeListener(new SeekBar.OnSeekBarChangeListener() {
            @Override public void onStartTrackingTouch(SeekBar bar) {
                dragging = true;
                dragUri = progressUri;
                uiHandler.removeCallbacks(progressTick);
            }
            @Override public void onProgressChanged(SeekBar bar, int value, boolean fromUser) {
                // No JNI call or decoding for every movement of the thumb.
            }
            @Override public void onStopTrackingTouch(SeekBar bar) {
                dragging = false;
                if (current == MainActivity.this && Native.LOADED && !dragUri.isEmpty()) {
                    apply(Native.nativeSeek(dragUri, bar.getProgress()));
                }
                refreshProgress();
            }
        });
    }

    private void refreshProgress() {
        uiHandler.removeCallbacks(progressTick);
        if (current != this || progressBar == null || dragging || !Native.LOADED) return;
        String raw = Native.nativeProgress();
        String[] parts = raw == null ? new String[0] : raw.split("\\|", 6);
        if (parts.length != 6) {
            progressUri = "";
            progressBar.setEnabled(false);
            progressBar.setProgress(0);
            progressTime.setText("--:-- / --:--");
            return;
        }
        progressUri = parts[5];
        progressBar.setEnabled("1".equals(parts[1]));
        progressBar.setProgress(Math.max(0, id(parts[0])));
        progressTime.setText(parts[3] + " / " + parts[4]);
        // One small read per second only on the visible playing screen. No background timer.
        if ("1".equals(parts[2])) uiHandler.postDelayed(progressTick, 1000);
    }

    private static int id(String text) {
        try {
            return Integer.parseInt(text.trim());
        } catch (NumberFormatException e) {
            return -1;
        }
    }

    private TextView label(String text, int color) {
        TextView view = new TextView(this);
        view.setText(text);
        view.setTextColor(color);
        view.setTypeface(Typeface.MONOSPACE);
        view.setTextSize(TypedValue.COMPLEX_UNIT_SP, 16);
        return view;
    }

    private TextView button(String text, final int id, int color) {
        TextView view = label(text, color);
        view.setMinHeight(dp(48));
        view.setGravity(Gravity.CENTER_VERTICAL);
        view.setClickable(true);
        view.setOnClickListener(new View.OnClickListener() {
            @Override
            public void onClick(View v) {
                click(id);
            }
        });
        return view;
    }

    private int dp(int value) {
        return Math.round(value * getResources().getDisplayMetrics().density);
    }

    /** Rows of the music list: the text of row i is asked from Rust when the row is drawn. */
    private final class Rows extends BaseAdapter {
        private final int color;
        private final int count;

        Rows(int color, int count) {
            this.color = color;
            this.count = count;
        }

        @Override
        public int getCount() {
            return count;
        }

        @Override
        public Object getItem(int position) {
            return null;
        }

        @Override
        public long getItemId(int position) {
            return position;
        }

        @Override
        public View getView(int position, View convertView, ViewGroup parent) {
            TextView view = convertView instanceof TextView
                    ? (TextView) convertView : label("", color);
            view.setMinHeight(dp(40));
            view.setGravity(Gravity.CENTER_VERTICAL);
            String text = Native.LOADED ? Native.nativeItem(position) : "";
            view.setText(text == null ? "" : text);
            view.setTextColor(color);
            return view;
        }
    }
}
