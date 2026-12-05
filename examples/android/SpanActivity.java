package org.spanos.demo;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;

public final class SpanActivity extends Activity {
    @Override
    public void onCreate(Bundle savedState) {
        super.onCreate(savedState);
        Log.i("SpanDemo", "Hello from Android APK bytecode.");
    }
}
