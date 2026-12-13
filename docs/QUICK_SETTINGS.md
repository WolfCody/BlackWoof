# BLACK WOOF Quick Settings tile

Add BLACK WOOF via Android Quick Settings → Edit. The tile starts or resumes the current/last local track without opening the Activity; tapping during playback pauses it. On a cold process, Rust restores the already-persisted URI and position. The foreground media service is promoted before requesting audio focus and starting playback. The tile queries Rust only while listening or on input; it never scans the library, starts playback on binding or uses a timer. Android chooses the tile layout and colors. No new requested permissions, JNI exports or dependencies. The service is protected by the system BIND_QUICK_SETTINGS_TILE caller permission.

Tile labels use the Android system locale (Russian/English), not the session-only player language. No last track: choose one in the player first. A missing/revoked URI or refused service/focus launch produces a short message; the tile does not open another app. The existing service notification remains responsible for background playback.

## Device acceptance (not yet verified)

- Android 15 / HyperOS: add via Edit, select a local track, close the Activity, tap to resume; tap again to pause.
- Cold process after normal stop: restore the saved URI and position, no main window.
- First installation with no track, removed file, revoked permission, unsupported/corrupt audio, audio focus denied.
- Verify tile follows app, notification, headset and natural-end state; quick repeated taps; locked screen and OEM battery restrictions.
- Check no playback on opening the shade, adding or removing the tile, no extra permissions or persistent settings.
- A force-stopped app or device-specific service restrictions may require manually opening the app again.
