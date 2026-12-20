package com.dzekiwolf.blackwoof;

import android.content.Context;
import android.content.pm.PackageManager;
import android.content.pm.PackageInfo;
import android.content.pm.Signature;
import java.security.MessageDigest;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.os.ParcelFileDescriptor;
import android.provider.MediaStore;
import android.provider.OpenableColumns;

/**
 * Static platform calls that Rust makes through JNI, because only Java can reach these Android
 * APIs. No decisions here, and none of these calls may call back into Rust synchronously.
 */
final class Platform {
    private static volatile Context app;

    private Platform() {
    }

    static void init(Context context) {
        app = context.getApplicationContext();
    }

    /** Called once by Native before loading the engine. Android 28+ supplies verified signers. */
    static boolean verifyOfficialSigner() {
        if (!ReleaseIdentity.ENFORCE) return true;
        Context context = app;
        if (context == null) return false;
        try {
            PackageInfo info = context.getPackageManager().getPackageInfo(
                    context.getPackageName(), PackageManager.GET_SIGNING_CERTIFICATES);
            if (info.signingInfo == null) return false;
            Signature[] signers = info.signingInfo.getApkContentsSigners();
            if (signers == null || signers.length != 1) return false;
            byte[] digest = MessageDigest.getInstance("SHA-256").digest(signers[0].toByteArray());
            StringBuilder hex = new StringBuilder(64);
            final char[] alphabet = "0123456789abcdef".toCharArray();
            for (byte b : digest) {
                hex.append(alphabet[(b & 0xff) >>> 4]).append(alphabet[b & 15]);
            }
            return ReleaseIdentity.CERT_SHA256.contentEquals(hex);
        } catch (Exception e) {
            return false;
        }
    }

    static String audioPermission() {
        return Build.VERSION.SDK_INT >= 33
                ? "android.permission.READ_MEDIA_AUDIO"
                : "android.permission.READ_EXTERNAL_STORAGE";
    }

    static boolean hasAudioPermission() {
        Context context = app;
        return context != null
                && context.checkSelfPermission(audioPermission()) == PackageManager.PERMISSION_GRANTED;
    }

    /**
     * Opens the URI and returns a detached descriptor, or -1. After detachFd() the descriptor
     * belongs to Rust; on any failure before that it is closed here.
     */
    static int openAudio(String uri) {
        Context context = app;
        if (context == null) {
            return -1;
        }
        ParcelFileDescriptor pfd = null;
        try {
            pfd = context.getContentResolver().openFileDescriptor(Uri.parse(uri), "r");
            if (pfd == null) {
                return -1;
            }
            return pfd.detachFd();
        } catch (Exception e) {
            if (pfd != null) {
                try {
                    pfd.close();
                } catch (Exception ignored) {
                    // nothing more to do
                }
            }
            return -1;
        }
    }

    /**
     * One query, made only when the user opens the list or presses refresh: id, title and
     * artist, folder and duration, one track per line, tab separated. Null if the query failed.
     */
    // The JNI library worker closes this cursor on every exit, including decode errors.
    static Cursor queryTracks() {
        Context context = app;
        if (context == null) {
            return null;
        }
        try {
            return context.getContentResolver().query(
                    MediaStore.Audio.Media.EXTERNAL_CONTENT_URI,
                    new String[] {
                            MediaStore.Audio.Media._ID,
                            MediaStore.Audio.Media.TITLE,
                            MediaStore.Audio.Media.ARTIST,
                            Build.VERSION.SDK_INT >= 29 ? "relative_path" : "_data",
                            MediaStore.Audio.Media.DURATION,
                            MediaStore.Audio.Media.DISPLAY_NAME },
                    // FLAC and other supported audio may not be classified as music by
                    // OEM MediaStore scanners. Keep music plus recognized audio files.
                    "(" + MediaStore.Audio.Media.IS_MUSIC + " != 0 OR "
                            + MediaStore.Audio.Media.DISPLAY_NAME + " LIKE ? OR "
                            + MediaStore.Audio.Media.DISPLAY_NAME + " LIKE ? OR "
                            + MediaStore.Audio.Media.DISPLAY_NAME + " LIKE ? OR "
                            + MediaStore.Audio.Media.DISPLAY_NAME + " LIKE ? OR "
                            + MediaStore.Audio.Media.MIME_TYPE + " IN (?,?))",
                    new String[] { "%.flac", "%.mp3", "%.wav", "%.ogg", "audio/flac", "audio/x-flac" },
                    MediaStore.Audio.Media.TITLE + " COLLATE NOCASE ASC");
        } catch (Exception e) {
            return null;
        }
    }

    /** Complete rows only. An empty batch ends the cursor, null aborts the refresh. */
    static String readTracks(Cursor cursor) {
        try {
            StringBuilder out = new StringBuilder();
            while (out.length() < 65536 && cursor.moveToNext()) {
                out.append(cursor.getLong(0)).append('\t')
                        .append(clean(cursor.getString(1))).append('\t')
                        .append(clean(cursor.getString(2))).append('\t')
                        .append(clean(folder(cursor.getString(3)))).append('\t')
                        .append(Math.max(0L, cursor.getLong(4))).append('\t')
                        .append(clean(cursor.getString(5))).append('\n');
            }
            return out.toString();
        } catch (Exception e) {
            return null;
        }
    }

    private static String folder(String path) {
        if (path == null) return "";
        if (Build.VERSION.SDK_INT >= 29) return path;
        int slash = path.lastIndexOf('/');
        return slash < 0 ? "" : path.substring(0, slash);
    }

    /** Only for a restored or externally opened item whose duration is not cached. */
    static long durationMs(String uri) {
        Context context = app;
        if (context == null) return 0;
        try (Cursor cursor = context.getContentResolver().query(Uri.parse(uri),
                new String[] { MediaStore.Audio.Media.DURATION }, null, null, null)) {
            return cursor != null && cursor.moveToFirst() ? Math.max(0L, cursor.getLong(0)) : 0;
        } catch (Exception e) {
            return 0;
        }
    }

    /** File name of a URI handed over by Android, or null. */
    static String displayName(String uri) {
        Context context = app;
        if (context == null) {
            return null;
        }
        try (Cursor cursor = context.getContentResolver().query(
                    Uri.parse(uri), new String[] { OpenableColumns.DISPLAY_NAME }, null, null, null)) {
            if (cursor != null && cursor.moveToFirst()) {
                return clean(cursor.getString(0));
            }
        } catch (Exception e) {
            // the name simply stays unknown
        }
        return null;
    }

    private static String clean(String s) {
        if (s == null) return "";
        // Bound pathological metadata from providers before crossing JNI.
        int end = Math.min(s.length(), 2048);
        if (end < s.length() && Character.isHighSurrogate(s.charAt(end - 1))) end--;
        return s.substring(0, end).replace('\t', ' ').replace('\n', ' ').replace('\r', ' ');
    }
}
