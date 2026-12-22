package com.dzekiwolf.blackwoof;

import android.app.Activity;
import android.app.PendingIntent;
import android.content.IntentSender;
import android.os.Build;
import android.os.SystemClock;
import android.widget.ScrollView;
import android.widget.Toast;
import android.widget.EditText;
import android.widget.SeekBar;
import android.graphics.Canvas;
import android.graphics.Paint;
import android.text.TextUtils;
import android.text.InputType;
import android.text.Editable;
import android.text.InputFilter;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.content.Context;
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
    private static final int REQUEST_OPEN_FILE = 2;
    private static final int REQUEST_DELETE_SYSTEM = 3;
    private static final int REQUEST_DELETE_RECOVERABLE = 4;
    private static final int REQUEST_DELETE_LEGACY_WRITE = 5;
    private static final long DELETE_TAP_WINDOW_MS = 5000;
    private static final int GRAY = 0xFFB0B0B0;
    private static final int RED = 0xFFFF3B30;

    private static volatile MainActivity current;
    static boolean isVisible() { return current != null; }
    private static final Handler main = new Handler(Looper.getMainLooper());
    // Only RAM: Android owns the actual grant and remembers a denial. Never poll permissions.
    private static boolean startupPermissionConsidered;
    private boolean audioPermissionPending;

    private LinearLayout outer;
    private LinearLayout host;
    private ScrollView playerScroll;
    private boolean scrollPlayer;
    private TextView deleteButton;
    private String actionUri = "";
    private boolean actionEnglish;
    private int deleteTaps;
    private long lastDeleteTap;
    private final Runnable expireDelete = () -> resetDeleteTaps();
    // Main-looper state. Retain across rotation or a temporary system confirmation.
    private static Deletion pendingDeletion;

    private static final class Deletion {
        final Uri original;
        final boolean english;
        Uri media;
        String alias = "";
        int request;
        Deletion(Uri original, boolean english) {
            this.original = original;
            this.english = english;
        }
    }
    private ListView list;
    private boolean onLibrary;
    private String lastScreen;
    private String screenKey = "";
    private final Handler uiHandler = new Handler(Looper.getMainLooper());
    private final AtomicBoolean renderQueued = new AtomicBoolean();
    private SeekBar progressBar;
    private EditText searchField;
    private LinearLayout searchRow;
    private TextView searchSubmit;
    private String appliedQuery = "";
    // One debounced task while typing; no polling or audio-library rescan.
    private boolean searchBusy;
    private long searchGeneration;
    private final Runnable searchDelay = this::applySearch;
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

        outer = new LinearLayout(this);
        outer.setOrientation(LinearLayout.VERTICAL);
        outer.setBackgroundColor(Color.BLACK);
        outer.setFitsSystemWindows(true);
        host = new LinearLayout(this);
        host.setOrientation(LinearLayout.VERTICAL);
        host.setFocusableInTouchMode(true);
        int pad = dp(16);
        host.setPadding(pad, pad, pad, pad);
        outer.addView(host, new LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        setContentView(outer);
        if (savedInstanceState != null && pendingDeletion == null) {
            String uri = savedInstanceState.getString("delete.uri");
            int request = savedInstanceState.getInt("delete.request", 0);
            if (uri != null && (request == REQUEST_DELETE_SYSTEM
                    || request == REQUEST_DELETE_RECOVERABLE || request == REQUEST_DELETE_LEGACY_WRITE)) {
                Deletion d = new Deletion(Uri.parse(uri), savedInstanceState.getBoolean("delete.en"));
                String media = savedInstanceState.getString("delete.media");
                d.media = media == null ? null : Uri.parse(media);
                d.alias = savedInstanceState.getString("delete.alias", "");
                d.request = request;
                pendingDeletion = d;
            }
        }

        if (savedInstanceState == null) {
            handleIntent(getIntent());
        }
        // onResume renders the first visible frame.
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        Deletion d = pendingDeletion;
        if (d != null && d.request != 0) {
            out.putString("delete.uri", d.original.toString());
            out.putString("delete.media", d.media == null ? null : d.media.toString());
            out.putString("delete.alias", d.alias);
            out.putBoolean("delete.en", d.english);
            out.putInt("delete.request", d.request);
        }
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
        PlayerService.visibilityChanged();
        render();
        if (searchBusy && searchField != null) uiHandler.postDelayed(searchDelay, 220);
        maybeRequestStartupAudioPermission();
    }

    @Override
    protected void onPause() {
        if (current == this) {
            current = null;
            PlayerService.visibilityChanged();
        }
        uiHandler.removeCallbacks(progressTick);
        uiHandler.removeCallbacks(searchDelay);
        resetDeleteTaps();
        dragging = false;
        super.onPause();
    }

    @Override
    public void onBackPressed() {
        if (onLibrary && Native.LOADED) {
            click(Native.ID_BACK);
        } else {
            super.onBackPressed();
        }
    }

    @Override
    public void onRequestPermissionsResult(int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQUEST_DELETE_LEGACY_WRITE) {
            Deletion d = pendingDeletion;
            if (d != null && d.request == requestCode) {
                d.request = 0;
                if (grantResults.length > 0 && grantResults[0] == PackageManager.PERMISSION_GRANTED) {
                    performDeletion(getApplicationContext(), d, true);
                } else finishDeletion(getApplicationContext(), d, false, true);
            }
            return;
        }
        if (requestCode == REQUEST_AUDIO) {
            audioPermissionPending = false;
            if (!Native.LOADED) return;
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
        openAudioUri(intent.getData(), intent.getFlags());
    }

    /** Both the picker and ACTION_VIEW use the same Rust playback entry point. */
    private void openAudioUri(Uri uri, int flags) {
        if (!Native.LOADED || uri == null || !"content".equals(uri.getScheme())) {
            return;
        }
        final Context app = getApplicationContext();
        dispatch(() -> {
            try {
                int grants = flags & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
                if ((grants & Intent.FLAG_GRANT_READ_URI_PERMISSION) != 0) {
                    app.getContentResolver().takePersistableUriPermission(uri, grants);
                }
            } catch (Exception e) {
                // Providers may grant access only for the current session.
            }
            return Native.nativeOpenExternal(uri.toString());
        });
    }

    /** Android's Storage Access Framework grants read access to the chosen document.
     * No broad storage permission, copies, or new playback path are needed. */
    private void chooseAudioFile() {
        Intent picker = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        picker.addCategory(Intent.CATEGORY_OPENABLE);
        picker.setType("*/*");
        picker.putExtra(Intent.EXTRA_MIME_TYPES, new String[] {
                "audio/*", "application/ogg", "application/mp4"
        });
        picker.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                | Intent.FLAG_GRANT_WRITE_URI_PERMISSION | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        // Only locally available documents when the provider honors this flag.
        picker.putExtra(Intent.EXTRA_LOCAL_ONLY, true);
        try {
            startActivityForResult(picker, REQUEST_OPEN_FILE);
        } catch (android.content.ActivityNotFoundException | SecurityException e) {
            android.widget.Toast.makeText(this, R.string.open_file_unavailable,
                    android.widget.Toast.LENGTH_SHORT).show();
        }
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQUEST_OPEN_FILE && resultCode == RESULT_OK && data != null) {
            openAudioUri(data.getData(), data.getFlags());
        } else if (requestCode == REQUEST_DELETE_SYSTEM || requestCode == REQUEST_DELETE_RECOVERABLE) {
            Deletion d = pendingDeletion;
            if (d == null || d.request != requestCode) return;
            d.request = 0;
            Context app = getApplicationContext();
            if (resultCode != RESULT_OK) {
                finishDeletion(app, d, false, true);
            } else if (requestCode == REQUEST_DELETE_SYSTEM) {
                // API 30+ RESULT_OK means the system completed the delete, not merely granted access.
                Native.control(() -> finishDeletion(app, d, true, false));
            } else {
                // Android 10 returned permission; the original delete must actually be retried.
                performDeletion(app, d, true);
            }
        }
        // Cancellation intentionally leaves the library and current playback untouched.
    }

    private static String words(boolean english, String ru, String en) {
        return english ? en : ru;
    }

    private boolean isCurrentTrack(String expected) {
        if (current != this || !"sound".equals(screenKey) || expected.isEmpty()
                || !expected.equals(actionUri)) return false;
        String raw = Native.LOADED ? Native.nativeProgress() : null;
        String[] parts = raw == null ? new String[0] : raw.split("\\|", 6);
        return parts.length == 6 && expected.equals(parts[5]);
    }

    private void resetDeleteTaps() {
        deleteTaps = 0;
        lastDeleteTap = 0;
        uiHandler.removeCallbacks(expireDelete);
        updateDeleteLabel();
    }

    private void updateDeleteLabel() {
        if (deleteButton == null) return;
        String label = words(actionEnglish, "УДАЛИТЬ", "DELETE");
        deleteButton.setText("[ " + label + (deleteTaps == 0 ? "" : " " + deleteTaps + "/3") + " ]");
    }

    private void shareTrack(final String uri, final boolean english) {
        resetDeleteTaps();
        if (!isCurrentTrack(uri)) { render(); return; }
        final Context app = getApplicationContext();
        // getType can be a slow provider call. No file buffering, encoding or copying.
        Native.control(() -> {
            try {
                Intent chooser = TrackActions.share(app, Uri.parse(uri));
                main.post(() -> {
                    MainActivity activity = current;
                    if (activity == null || !activity.isCurrentTrack(uri)) return;
                    try { activity.startActivity(chooser); }
                    catch (RuntimeException e) {
                        Toast.makeText(app, words(english, "Не удалось поделиться файлом",
                                "Unable to share file"), Toast.LENGTH_SHORT).show();
                    }
                });
            } catch (RuntimeException e) {
                main.post(() -> Toast.makeText(app, words(english, "Файл недоступен",
                        "File unavailable"), Toast.LENGTH_SHORT).show());
            }
        });
    }

    private void tapDelete(String uri, boolean english) {
        if (pendingDeletion != null || !isCurrentTrack(uri)) {
            resetDeleteTaps();
            return;
        }
        long now = SystemClock.elapsedRealtime();
        if (now - lastDeleteTap > DELETE_TAP_WINDOW_MS) resetDeleteTaps();
        lastDeleteTap = now;
        if (++deleteTaps < 3) {
            updateDeleteLabel();
            uiHandler.removeCallbacks(expireDelete);
            uiHandler.postDelayed(expireDelete, DELETE_TAP_WINDOW_MS);
            return;
        }
        resetDeleteTaps();
        Deletion d = new Deletion(Uri.parse(uri), english);
        pendingDeletion = d;
        performDeletion(getApplicationContext(), d, false);
    }

    private static void performDeletion(Context app, Deletion d, boolean authorized) {
        Native.control(() -> {
            try {
                if (!authorized) {
                    d.media = TrackActions.mediaUri(app, d.original);
                    d.alias = TrackActions.libraryAlias(d.media);
                }
                if (d.media == null) {
                    finishDeletion(app, d, TrackActions.deleteDocument(app, d.original), false);
                } else if (Build.VERSION.SDK_INT >= 30) {
                    launchDeleteRequest(app, d, TrackActions.systemDelete(app, d.media), REQUEST_DELETE_SYSTEM);
                } else if (Build.VERSION.SDK_INT == 28 && app.checkSelfPermission(
                        android.Manifest.permission.WRITE_EXTERNAL_STORAGE) != PackageManager.PERMISSION_GRANTED) {
                    main.post(() -> {
                        MainActivity activity = current;
                        if (activity == null || authorized) { finishDeletion(app, d, false, false); return; }
                        d.request = REQUEST_DELETE_LEGACY_WRITE;
                        activity.requestPermissions(new String[] { android.Manifest.permission.WRITE_EXTERNAL_STORAGE },
                                REQUEST_DELETE_LEGACY_WRITE);
                    });
                } else {
                    try {
                        finishDeletion(app, d, TrackActions.deleteMedia(app, d.media), false);
                    } catch (SecurityException e) {
                        PendingIntent request = authorized ? null : TrackActions.recoverableDelete(e);
                        if (request == null) finishDeletion(app, d, false, false);
                        else launchDeleteRequest(app, d, request, REQUEST_DELETE_RECOVERABLE);
                    }
                }
            } catch (Exception e) {
                finishDeletion(app, d, false, false);
            }
        });
    }

    private static void launchDeleteRequest(Context app, Deletion d, PendingIntent request, int code) {
        main.post(() -> {
            MainActivity activity = current;
            if (activity == null || pendingDeletion != d) { finishDeletion(app, d, false, true); return; }
            try {
                d.request = code;
                activity.startIntentSenderForResult(request.getIntentSender(), code, null, 0, 0, 0);
            } catch (IntentSender.SendIntentException | RuntimeException e) {
                finishDeletion(app, d, false, false);
            }
        });
    }

    /** Success is reported only after actual deletion. Native work stays off the UI looper. */
    private static void finishDeletion(Context app, Deletion d, boolean deleted, boolean cancelled) {
        if (deleted) Native.nativeTrackDeleted(d.original.toString(), d.alias);
        main.post(() -> {
            if (pendingDeletion == d) pendingDeletion = null;
            Toast.makeText(app, deleted
                    ? words(d.english, "Трек удалён с устройства", "Track deleted from device")
                    : cancelled ? words(d.english, "Удаление отменено", "Deletion cancelled")
                    : words(d.english, "Не удалось удалить файл: нет доступа или файл недоступен",
                        "Unable to delete: access denied or file unavailable"), Toast.LENGTH_SHORT).show();
        });
    }

    private void addSoundHeader(String uri, String title, boolean english, int color) {
        actionEnglish = english;
        LinearLayout row = new LinearLayout(this);
        row.setOrientation(LinearLayout.HORIZONTAL);
        row.setGravity(Gravity.CENTER_VERTICAL);
        TextView heading = label(words(english, "ЗВУК", "SOUND"), color);
        row.addView(heading, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
        TextView share = label(words(english, "[ ПОДЕЛИТЬСЯ ]", "[ SHARE ]"), color);
        deleteButton = label("", color);
        updateDeleteLabel();
        // Reserve the widest counter up front, keeping both touch targets stationary.
        int available = dp(getResources().getConfiguration().screenWidthDp)
                - host.getPaddingLeft() - host.getPaddingRight();
        int headingWidth = (int) Math.ceil(heading.getPaint().measureText(heading.getText().toString()));
        int limit = Math.max(dp(48), (available - headingWidth - dp(8)) / 2);
        for (TextView button : new TextView[] { share, deleteButton }) {
            String widest = button == share ? share.getText().toString()
                    : words(english, "[ УДАЛИТЬ 2/3 ]", "[ DELETE 2/3 ]");
            int width = (int) Math.ceil(button.getPaint().measureText(widest)) + dp(8);
            button.setMinHeight(dp(48));
            button.setPaddingRelative(dp(6), 0, 0, 0);
            button.setGravity(Gravity.END | Gravity.CENTER_VERTICAL);
            button.setMaxLines(1);
            button.setAutoSizeTextTypeUniformWithConfiguration(dp(9), Math.max(dp(10), (int) button.getTextSize()),
                    1, TypedValue.COMPLEX_UNIT_PX);
            button.setEnabled(!uri.isEmpty());
            if (uri.isEmpty()) button.setAlpha(0.5f);
            row.addView(button, new LinearLayout.LayoutParams(Math.min(width, limit),
                    ViewGroup.LayoutParams.WRAP_CONTENT));
        }
        if (!uri.isEmpty()) {
            share.setOnClickListener(v -> shareTrack(uri, english));
            deleteButton.setOnClickListener(v -> tapDelete(uri, english));
        }
        host.addView(row);
        if (!title.isEmpty() && getResources().getConfiguration().screenHeightDp >= 420) {
            TextView track = label(title, color);
            track.setSingleLine(true);
            track.setEllipsize(android.text.TextUtils.TruncateAt.END);
            track.setGravity(Gravity.END);
            host.addView(track);
        }
    }

    /** Extra controls must not push the player off small screens or large font settings. */
    private void configurePlayerScroll(boolean player) {
        if (scrollPlayer == player) return;
        scrollPlayer = player;
        if (host.getParent() instanceof ViewGroup) ((ViewGroup) host.getParent()).removeView(host);
        outer.removeAllViews();
        if (player) {
            playerScroll = new ScrollView(this);
            playerScroll.setFillViewport(true);
            playerScroll.setVerticalScrollBarEnabled(false);
            playerScroll.addView(host, new ScrollView.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
            outer.addView(playerScroll, new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        } else {
            playerScroll = null;
            outer.addView(host, new LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
        }
    }

    private void click(int id) {
        if (id == Native.ID_CLEAR_SEARCH && searchField != null) {
            // Reset both the visible draft and the Rust filter. Invalidate any older query.
            searchField.setText("");
            uiHandler.removeCallbacks(searchDelay);
            searchBusy = true;
            searchGeneration++;
            applySearch();
            return;
        }
        if (deleteTaps != 0) resetDeleteTaps();
        dispatch(() -> Native.nativeClick(id));
    }

    private interface Action { int run(); }

    private void dispatch(Action action) {
        final Context app = getApplicationContext();
        Native.control(() -> {
            final int effects = action.run();
            if (effects == 0) return;
            main.post(() -> {
                if ((effects & Native.EFFECT_START_SERVICE) != 0) startPlaybackService(app);
                // Rotation or a picker can replace the original Activity while opening a URI.
                MainActivity activity = current;
                if (activity != null) activity.apply(effects);
            });
        });
    }

    private void seek(String uri, int value) {
        dispatch(() -> Native.nativeSeek(uri, value));
    }

    /** Things only a visible Activity can do, as Rust asked. */
    private void apply(int effects) {
        if ((effects & Native.EFFECT_REQUEST_PERMISSION) != 0) {
            requestAudioPermission();
        }
        if ((effects & Native.EFFECT_OPEN_FILE) != 0) {
            chooseAudioFile();
        }
    }

    // Ask on the first normal launcher entry, not on a tile, service, or ACTION_VIEW.
    // A previous denial that requires a rationale stays an explicit Music-screen action.
    private void maybeRequestStartupAudioPermission() {
        if (startupPermissionConsidered || !Native.LOADED || getIntent() == null
                || !Intent.ACTION_MAIN.equals(getIntent().getAction())) return;
        startupPermissionConsidered = true;
        if (!Platform.hasAudioPermission()
                && !shouldShowRequestPermissionRationale(Platform.audioPermission())) {
            requestAudioPermission();
        }
    }

    private void requestAudioPermission() {
        if (audioPermissionPending || Platform.hasAudioPermission()) return;
        startupPermissionConsidered = true;
        audioPermissionPending = true;
        requestPermissions(new String[] { Platform.audioPermission() }, REQUEST_AUDIO);
    }

    /**
     * Starts the foreground service from a user action while this Activity is visible (the
     * Android 15/17 rule). The service ends itself when Rust says playback is over, and leaving
     * this screen does not stop the music.
     */
    private static void startPlaybackService(Context app) {
        if (PlayerService.isRunning()) return;
        try {
            app.startForegroundService(new Intent(app, PlayerService.class));
        } catch (RuntimeException e) {
            // A gated worker has no way to get focus without its service.
            Native.control(() -> {
                if (!PlayerService.isRunning()) Native.nativeShutdown();
            });
        }
    }

    private void render() {
        String screen = Native.LOADED ? Native.nativeScreen() : null;
        if (screen == null) {
            screen = "S|gray\nT|BLACK WOOF\nT|" + (Native.SIGNATURE_OK
                    ? "Audio engine is not loaded"
                    : "Unofficial signature / Неофициальная подпись");
        }
        // The Rust snapshot already carries the count and screen identity. Keep the
        // existing views if the header is unchanged, but refresh visible row content.
        if (screen.equals(lastScreen)) {
            if (list != null) {
                ((BaseAdapter) list.getAdapter()).notifyDataSetChanged();
                list.setEnabled(!searchBusy);
            }
            refreshProgress();
            return;
        }
        String[] lines = screen.split("\n");
        int color = GRAY;
        String nextKey = "";
        String nextActionUri = "";
        onLibrary = false;
        for (String line : lines) {
            if (line.startsWith("S|")) {
                color = line.endsWith("red") ? RED : GRAY;
            } else if (line.startsWith("K|")) {
                onLibrary = line.endsWith("library");
            } else if (line.startsWith("V|")) {
                nextKey = line.substring(2);
            } else if (line.startsWith("X|")) {
                String[] parts = line.split("\\|", 4);
                if (parts.length == 4) nextActionUri = parts[3];
            }
        }
        int first = 0;
        int top = 0;
        if (list != null && !nextKey.isEmpty() && nextKey.equals(screenKey)) {
            first = list.getFirstVisiblePosition();
            View row = list.getChildAt(0);
            top = row == null ? 0 : row.getTop();
        }
        String oldQuery = appliedQuery;
        boolean keepSearch = "music".equals(nextKey) && "music".equals(screenKey)
                && searchRow != null && searchRow.getParent() == host;
        if (!nextActionUri.equals(actionUri)) resetDeleteTaps();
        actionUri = nextActionUri;
        deleteButton = null;
        configurePlayerScroll("player".equals(nextKey));
        lastScreen = screen;
        screenKey = nextKey;
        uiHandler.removeCallbacks(progressTick);
        progressBar = null;
        progressTime = null;
        dragging = false;
        // Keep the actual focused editor attached while results change. Rebuilding
        // it for each response would dismiss the IME, move the cursor and lose drafts.
        if (keepSearch) {
            for (int i = host.getChildCount() - 1; i >= 0; i--) {
                if (host.getChildAt(i) != searchRow) host.removeViewAt(i);
            }
        } else {
            uiHandler.removeCallbacks(searchDelay);
            searchGeneration++;
            searchBusy = false;
            host.removeAllViews();
            host.requestFocus();
            searchField = null;
            searchRow = null;
            searchSubmit = null;
        }
        list = null;
        int insertAt = 0;
        for (String line : lines) {
            if (line.startsWith("T|")) {
                host.addView(label(line.substring(2), color), insertAt++);
            } else if (line.startsWith("B|")) {
                String[] parts = line.split("\\|", 3);
                if (parts.length == 3) {
                    host.addView(button(parts[2], id(parts[1]), color), insertAt++);
                }
            } else if (line.startsWith("A|")) {
                // A non-clickable heading and a single action at the right edge.
                String[] parts = line.split("\\|", 4);
                if (parts.length == 4) {
                    LinearLayout row = new LinearLayout(this);
                    row.setOrientation(LinearLayout.HORIZONTAL);
                    row.setGravity(Gravity.CENTER_VERTICAL);
                    TextView heading = label(parts[1], color);
                    row.addView(heading, new LinearLayout.LayoutParams(
                            0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
                    TextView action = button(parts[3], id(parts[2]), color);
                    action.setGravity(Gravity.RIGHT | Gravity.CENTER_VERTICAL);
                    row.addView(action, new LinearLayout.LayoutParams(
                            ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
                    host.addView(row, insertAt++);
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
                host.addView(row, insertAt++);
            } else if (line.startsWith("Q|")) {
                String[] parts = line.split("\\|", 3);
                if (parts.length == 3) {
                    appliedQuery = parts[2];
                    if (!oldQuery.equals(appliedQuery)) {
                        first = 0;
                        top = 0;
                    }
                    if (keepSearch) {
                        searchField.setHint(parts[1] + "...");
                        searchField.setContentDescription(parts[1]);
                        searchField.setTextColor(color);
                        searchField.setHintTextColor(color);
                        searchSubmit.setText("[ " + parts[1] + " ]");
                        searchSubmit.setTextColor(color);
                    } else {
                        addSearch(parts[1], appliedQuery, color, insertAt);
                    }
                    insertAt++;
                }
            } else if (line.startsWith("X|")) {
                String[] parts = line.split("\\|", 4);
                if (parts.length == 4) addSoundHeader(parts[3], parts[2], "en".equals(parts[1]), color);
                insertAt = host.getChildCount();
            } else if (line.startsWith("P|")) {
                addProgress(color);
                insertAt = host.getChildCount();
            } else if (line.startsWith("LIST|")) {
                list = new ListView(this);
                list.setDivider(null);
                int count = Math.max(0, id(line.substring(5)));
                list.setAdapter(new Rows(color, count));
                list.setOnItemClickListener(new AdapterView.OnItemClickListener() {
                    @Override
                    public void onItemClick(AdapterView<?> parent, View view, int position, long rowId) {
                        // The previous result set must never select a row from a newer query.
                        if (parent == list && !searchBusy) click(Native.ID_ITEM_BASE + position);
                    }
                });
                list.setEnabled(!searchBusy);
                host.addView(list, insertAt++, new LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f));
                if (count > 0) {
                    list.setSelectionFromTop(Math.min(first, count - 1), top);
                }
            }
        }
        refreshProgress();
    }

    private void addSearch(String caption, String text, int color, int insertAt) {
        searchRow = new LinearLayout(this);
        searchRow.setOrientation(LinearLayout.HORIZONTAL);
        searchField = new EditText(this);
        searchField.setSingleLine(true);
        searchField.setFilters(new InputFilter[] { new InputFilter.LengthFilter(256) });
        searchField.setInputType(InputType.TYPE_CLASS_TEXT);
        searchField.setImeOptions(EditorInfo.IME_ACTION_SEARCH);
        searchField.setTypeface(Typeface.MONOSPACE);
        searchField.setTextSize(TypedValue.COMPLEX_UNIT_SP, 16);
        searchField.setTextColor(color);
        searchField.setHintTextColor(color);
        searchField.setBackgroundColor(Color.BLACK);
        // Keep the framework cursor: custom cursor drawables can interact poorly with OEM editors.
        searchField.setPadding(0, 0, dp(4), 0);
        searchField.setMinHeight(dp(48));
        searchField.setHint(caption + "...");
        searchField.setText(text);
        searchField.setContentDescription(caption);
        searchField.setOnEditorActionListener(new TextView.OnEditorActionListener() {
            @Override public boolean onEditorAction(TextView view, int action, KeyEvent event) {
                if (action == EditorInfo.IME_ACTION_SEARCH ||
                        (event != null && event.getKeyCode() == KeyEvent.KEYCODE_ENTER)) {
                    if (event == null || event.getAction() == KeyEvent.ACTION_DOWN) submitSearch();
                    return true;
                }
                return false;
            }
        });
        searchField.addTextChangedListener(new TextWatcher() {
            @Override public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
            @Override public void onTextChanged(CharSequence s, int start, int before, int count) {
                searchGeneration++;
                searchBusy = true;
                if (list != null) list.setEnabled(false);
                uiHandler.removeCallbacks(searchDelay);
                uiHandler.postDelayed(searchDelay, 220);
            }
            @Override public void afterTextChanged(Editable s) {}
        });
        searchRow.addView(searchField, new LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f));
        searchSubmit = label("[ " + caption + " ]", color);
        searchSubmit.setMinHeight(dp(48));
        searchSubmit.setGravity(Gravity.CENTER_VERTICAL);
        searchSubmit.setOnClickListener(view -> submitSearch());
        searchRow.addView(searchSubmit);
        host.addView(searchRow, insertAt);
    }

    private void applySearch() {
        uiHandler.removeCallbacks(searchDelay);
        if (searchField == null || current != this || !Native.LOADED) return;
        final String text = searchField.getText().toString();
        final long generation = ++searchGeneration;
        searchBusy = true;
        if (list != null) list.setEnabled(false);
        Native.control(() -> {
            Native.nativeSearch(text);
            uiHandler.post(() -> {
                // Older query responses may still render their counts, but must never
                // overwrite a newer draft or unlock stale list rows.
                if (current != this || generation != searchGeneration || searchField == null) return;
                searchBusy = false;
                render();
            });
        });
    }

    private void submitSearch() {
        if (searchField == null || !Native.LOADED) return;
        InputMethodManager keyboard = (InputMethodManager) getSystemService(Context.INPUT_METHOD_SERVICE);
        if (keyboard != null) keyboard.hideSoftInputFromWindow(searchField.getWindowToken(), 0);
        searchField.clearFocus();
        host.requestFocus();
        applySearch();
    }

    /** Draw only the monospaced character line, but retain Android SeekBar's touch,
     * keyboard and accessibility semantics. No bitmap, gradient or animation. */
    private final class TextSeekBar extends SeekBar {
        private final Paint ink = new Paint(Paint.ANTI_ALIAS_FLAG);
        private final StringBuilder chars = new StringBuilder(26);
        private final float normalSize;
        TextSeekBar(int color) {
            super(MainActivity.this);
            ink.setTypeface(Typeface.MONOSPACE);
            ink.setColor(color);
            normalSize = TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, 16,
                    getResources().getDisplayMetrics());
            setThumb(null);
            setThumbOffset(0);
            setLayoutDirection(View.LAYOUT_DIRECTION_LTR);
            setBackgroundColor(Color.BLACK);
            setPadding(0, 0, 0, 0);
            setMinimumHeight(dp(48));
        }
        @Override protected void onSizeChanged(int w, int h, int oldw, int oldh) {
            super.onSizeChanged(w, h, oldw, oldh);
            ink.setTextSize(normalSize);
            float cell = Math.min(ink.measureText("-"), w / 26f);
            // Match native touch coordinates to the centers of the first and last glyphs.
            setPadding(Math.round(cell * 1.5f), 0, Math.max(0, w - Math.round(cell * 24.5f)), 0);
        }
        @Override protected synchronized void onDraw(Canvas canvas) {
            int cells = 24;
            int at = Math.min(cells - 1, Math.max(0,
                    Math.round(getProgress() * (cells - 1) / (float) Math.max(1, getMax()))));
            chars.setLength(0);
            chars.append('[');
            for (int i = 0; i < cells; i++) chars.append(i < at ? '=' : i == at ? '>' : '-');
            chars.append(']');
            ink.setTextSize(normalSize);
            float width = ink.measureText(chars, 0, chars.length());
            if (width > getWidth() && getWidth() > 0) ink.setTextSize(normalSize * getWidth() / width);
            // Canvas's CharSequence overload is API 23+, safe at our minSdk 28.
            float baseline = (getHeight() - ink.ascent() - ink.descent()) / 2f;
            canvas.drawText(chars, 0, chars.length(), 0f, baseline, ink);
        }
    }

    private void addProgress(int color) {
        progressBar = new TextSeekBar(color);
        progressBar.setMax(1000);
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
                // Programmatic updates already invalidate SeekBar through setProgress.
                if (fromUser) bar.invalidate();
                // Drag commits only on release; keyboard/accessibility changes are discrete.
                if (fromUser && !dragging && current == MainActivity.this && Native.LOADED
                        && !progressUri.isEmpty()) seek(progressUri, value);
            }
            @Override public void onStopTrackingTouch(SeekBar bar) {
                dragging = false;
                if (current == MainActivity.this && Native.LOADED && !dragUri.isEmpty()) {
                    seek(dragUri, bar.getProgress());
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
            if (!TextUtils.equals(progressTime.getText(), "--:-- / --:--")) {
                progressTime.setText("--:-- / --:--");
            }
            return;
        }
        progressUri = parts[5];
        progressBar.setEnabled("1".equals(parts[1]));
        int value = Math.max(0, id(parts[0]));
        if (progressBar.getProgress() != value) progressBar.setProgress(value);
        String time = parts[3] + " / " + parts[4];
        if (!TextUtils.equals(progressTime.getText(), time)) progressTime.setText(time);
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
            view.setMaxLines(2);
            view.setEllipsize(TextUtils.TruncateAt.END);
            view.setGravity(Gravity.CENTER_VERTICAL);
            String text = Native.LOADED ? Native.nativeItem(position) : "";
            view.setText(text == null ? "" : text);
            view.setTextColor(color);
            return view;
        }
    }
}
