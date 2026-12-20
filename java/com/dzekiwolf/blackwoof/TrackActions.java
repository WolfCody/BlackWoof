package com.dzekiwolf.blackwoof;

import android.app.PendingIntent;
import android.app.RecoverableSecurityException;
import android.content.ClipData;
import android.content.ContentResolver;
import android.content.ContentUris;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.os.Build;
import android.provider.DocumentsContract;
import android.provider.MediaStore;
import java.util.Collections;
import java.util.List;

/** Android file operations only. Rust owns playback and the in-memory/persistent queue. */
final class TrackActions {
    private TrackActions() {}

    static Intent share(Context context, Uri uri) {
        if (!"content".equals(uri.getScheme())) throw new IllegalArgumentException("Not content");
        String type = context.getContentResolver().getType(uri);
        if (type == null || (!type.startsWith("audio/") && !type.equals("application/ogg"))) {
            type = "audio/*";
        }
        Intent send = new Intent(Intent.ACTION_SEND);
        send.setType(type);
        send.putExtra(Intent.EXTRA_STREAM, uri);
        send.setClipData(ClipData.newRawUri("BLACK WOOF", uri));
        send.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        return Intent.createChooser(send, null);
    }

    private static boolean isAudioMedia(Uri uri) {
        if (uri == null || !"content".equals(uri.getScheme()) || !"media".equals(uri.getAuthority())) return false;
        List<String> parts = uri.getPathSegments();
        if (parts.size() != 4 || "internal".equals(parts.get(0)) || !"audio".equals(parts.get(1)) || !"media".equals(parts.get(2))) return false;
        try { return ContentUris.parseId(uri) >= 0; }
        catch (RuntimeException e) { return false; }
    }

    /** A library row uses the merged external Audio collection. Match it on deletion too. */
    static String libraryAlias(Uri uri) {
        if (!isAudioMedia(uri)) return "";
        return ContentUris.withAppendedId(MediaStore.Audio.Media.EXTERNAL_CONTENT_URI,
                ContentUris.parseId(uri)).toString();
    }

    /** Map a SAF document to the MediaStore audio item whenever Android exposes a mapping. */
    static Uri mediaUri(Context context, Uri original) {
        if (isAudioMedia(original)) return original;
        if (Build.VERSION.SDK_INT >= 29 && DocumentsContract.isDocumentUri(context, original)) {
            try {
                Uri mapped = MediaStore.getMediaUri(context, original);
                if (isAudioMedia(mapped)) return mapped;
                // Some document providers map to MediaStore.Files rather than Audio.
                if (mapped != null && "media".equals(mapped.getAuthority())) {
                    List<String> parts = mapped.getPathSegments();
                    String type = context.getContentResolver().getType(mapped);
                    if (parts.size() == 3 && "file".equals(parts.get(1)) && isAudioType(type)) {
                        return ContentUris.withAppendedId(MediaStore.Audio.Media.getContentUri(parts.get(0)),
                                ContentUris.parseId(mapped));
                    }
                }
            } catch (RuntimeException ignored) {
                // Fall back to the provider's supported document deletion, never a guessed path.
            }
        }
        return null;
    }

    private static boolean isAudioType(String type) {
        return type != null && (type.startsWith("audio/") || type.equals("application/ogg"));
    }

    static PendingIntent systemDelete(Context context, Uri media) {
        if (Build.VERSION.SDK_INT < 30 || !isAudioMedia(media)) throw new IllegalArgumentException("Invalid media");
        return MediaStore.createDeleteRequest(context.getContentResolver(), Collections.singletonList(media));
    }

    /** API 28/29 or an already authorized MediaStore item. Return true only if a row was deleted. */
    static boolean deleteMedia(Context context, Uri media) {
        if (!isAudioMedia(media)) return false;
        return context.getContentResolver().delete(media, null, null) > 0;
    }

    static PendingIntent recoverableDelete(SecurityException error) {
        if (Build.VERSION.SDK_INT == 29 && error instanceof RecoverableSecurityException) {
            return ((RecoverableSecurityException) error).getUserAction().getActionIntent();
        }
        return null;
    }

    /** Only a single audio document, only if its provider supports real deletion.
     * Never delete a folder, arbitrary content URI, a cached copy, or a filesystem path. */
    static boolean deleteDocument(Context context, Uri uri) throws java.io.FileNotFoundException {
        if (!DocumentsContract.isDocumentUri(context, uri)) return false;
        ContentResolver resolver = context.getContentResolver();
        if (!isAudioType(resolver.getType(uri))) return false;
        try (Cursor cursor = resolver.query(uri, new String[] {
                DocumentsContract.Document.COLUMN_FLAGS }, null, null, null)) {
            if (cursor == null || !cursor.moveToFirst()
                    || (cursor.getLong(0) & DocumentsContract.Document.FLAG_SUPPORTS_DELETE) == 0) return false;
        }
        return DocumentsContract.deleteDocument(resolver, uri);
    }
}
