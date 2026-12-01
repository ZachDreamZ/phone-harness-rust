package com.bench.securefixture;

import android.app.Activity;
import android.os.Bundle;
import android.view.WindowManager;

/** Renders the shared animated pattern with no secure flag set. */
public class NormalActivity extends Activity {

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        // Keeps the panel awake so the capture window is never a dim or lock screen.
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        setTitle("secure-fixture normal");
        setContentView(new PatternView(this));
    }
}
