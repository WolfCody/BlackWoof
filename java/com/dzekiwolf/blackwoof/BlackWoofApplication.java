package com.dzekiwolf.blackwoof;

import android.app.Application;

/** Initialize the application context before any Activity, service or tile uses Native. */
public final class BlackWoofApplication extends Application {
    @Override public void onCreate() {
        super.onCreate();
        Platform.init(this);
    }
}
