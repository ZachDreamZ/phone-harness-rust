package com.bench.securefixture;

import android.content.Context;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.util.AttributeSet;
import android.view.View;

/**
 * Shared animated colour pattern. Both fixture activities inflate this exact view, so the only
 * difference between the two screens is the window flag set by {@link SecureActivity}.
 *
 * The pattern is 32 full-width hue bands that cycle over time plus a sweeping white bar, so two
 * screenshots taken at different moments never look identical. A FLAG_SECURE window renders
 * nothing to screencap and comes back black.
 */
public class PatternView extends View {

    private static final int BANDS = 32;
    private static final float HUE_DEGREES_PER_SECOND = 40f;
    private static final float SWEEP_PX_PER_SECOND = 240f;
    private static final int SWEEP_WIDTH_PX = 24;
    private static final long FRAME_DELAY_MS = 33L;

    private final Paint paint = new Paint();
    private final float[] hsv = {0f, 0.85f, 1f};
    private long startNanos;
    private boolean running;

    private final Runnable frame = new Runnable() {
        @Override
        public void run() {
            if (running) {
                invalidate();
            }
        }
    };

    public PatternView(Context context) {
        super(context);
    }

    public PatternView(Context context, AttributeSet attrs) {
        super(context, attrs);
    }

    @Override
    protected void onAttachedToWindow() {
        super.onAttachedToWindow();
        running = true;
        startNanos = System.nanoTime();
    }

    @Override
    protected void onDetachedFromWindow() {
        running = false;
        super.onDetachedFromWindow();
    }

    @Override
    protected void onDraw(Canvas canvas) {
        int width = getWidth();
        int height = getHeight();
        if (width <= 0 || height <= 0) {
            return;
        }

        float seconds = (System.nanoTime() - startNanos) / 1_000_000_000f;
        float bandHeight = height / (float) BANDS;

        for (int i = 0; i < BANDS; i++) {
            hsv[0] = (i * (360f / BANDS) + seconds * HUE_DEGREES_PER_SECOND) % 360f;
            paint.setColor(Color.HSVToColor(hsv));
            canvas.drawRect(0f, i * bandHeight, width, (i + 1) * bandHeight, paint);
        }

        paint.setColor(Color.WHITE);
        float sweepX = (seconds * SWEEP_PX_PER_SECOND) % (width + SWEEP_WIDTH_PX);
        canvas.drawRect(sweepX - SWEEP_WIDTH_PX, 0f, sweepX, height, paint);

        if (running) {
            postInvalidateDelayed(FRAME_DELAY_MS);
        }
    }
}
