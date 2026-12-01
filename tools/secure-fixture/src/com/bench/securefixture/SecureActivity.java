package com.bench.securefixture;

import android.app.Activity;
import android.os.Bundle;
import android.view.WindowManager;

/** Renders the shared animated pattern under FLAG_SECURE. */
public class SecureActivity extends Activity {

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        // Keeps the panel awake so the capture window is never a dim or lock screen.
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        getWindow().setFlags(
                WindowManager.LayoutParams.FLAG_SECURE,
                WindowManager.LayoutParams.FLAG_SECURE);
        setTitle("secure-fixture secure");
        setContentView(new PatternView(this));
    }
}
