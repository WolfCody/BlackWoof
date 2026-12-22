package com.dzekiwolf.blackwoof;

/** MediaStore.Audio selection. No probing, permission changes, IO or decoder work.
 * The container suffix does not guarantee support for every codec inside it. */
final class MediaFormats {
    private static final String[] EXTENSIONS = {
        "mp1", "mp2", "mp3", "flac", "alac", "m4a", "m4b", "mp4", "aac", "adts",
        "wav", "wave", "ogg", "oga", "aif", "aiff", "aifc", "caf", "mka", "webm"
    };
    private static final String[] MIME_TYPES = {
        "audio/flac", "audio/x-flac", "audio/mp4", "audio/m4a", "audio/x-m4a",
        "audio/alac", "audio/x-alac", "audio/aac", "audio/x-aac", "application/mp4"
    };

    private MediaFormats() {}

    static String librarySelection() {
        StringBuilder sql = new StringBuilder("(is_music != 0");
        for (String ignored : EXTENSIONS) sql.append(" OR LOWER(_display_name) LIKE ?");
        sql.append(" OR LOWER(mime_type) IN (");
        for (int i = 0; i < MIME_TYPES.length; i++) {
            if (i > 0) sql.append(',');
            sql.append('?');
        }
        return sql.append("))").toString();
    }

    static String[] libraryArgs() {
        String[] args = new String[EXTENSIONS.length + MIME_TYPES.length];
        for (int i = 0; i < EXTENSIONS.length; i++) args[i] = "%." + EXTENSIONS[i];
        System.arraycopy(MIME_TYPES, 0, args, EXTENSIONS.length, MIME_TYPES.length);
        return args;
    }
}
