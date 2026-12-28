package org.resumo.render;

import android.graphics.SurfaceTexture;
import android.os.Handler;
import android.os.Looper;

/** Only wake the renderer here. GL texture work stays on the render thread. */
public final class FrameWake implements SurfaceTexture.OnFrameAvailableListener {
    private static native void ready();
    public static void watch(SurfaceTexture video, SurfaceTexture subtitles) {
        Handler main = new Handler(Looper.getMainLooper());
        FrameWake listener = new FrameWake();
        video.setOnFrameAvailableListener(listener, main);
        subtitles.setOnFrameAvailableListener(listener, main);
    }

    @Override public void onFrameAvailable(SurfaceTexture surface) {
        ready();
    }
}
