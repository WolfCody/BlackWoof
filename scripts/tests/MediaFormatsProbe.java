package com.dzekiwolf.blackwoof;

/** Emits the actual Android query predicate/args for an independent SQLite regression. */
public final class MediaFormatsProbe {
    public static void main(String[] args) {
        System.out.println(MediaFormats.librarySelection());
        for (String argument : MediaFormats.libraryArgs()) System.out.println(argument);
    }
}
