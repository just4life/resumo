package org.resumo.app;

import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;

/** Hand each external video to the player once, including singleTask re-entry. */
public final class PlayerActivity extends NativeActivity {
    private Uri pending;
    private boolean listening;

    private synchronized void accept(Intent intent) {
        if (!Intent.ACTION_VIEW.equals(intent.getAction()) || intent.getData() == null) return;
        String scheme = intent.getScheme();
        if (!"file".equals(scheme) && !"content".equals(scheme) && !"http".equals(scheme)
                && !"https".equals(scheme) && !"rtsp".equals(scheme)) return;
        pending = intent.getData();
        if (listening) Playback.action(Playback.OPEN, 0);
    }

    @Override protected void onCreate(Bundle state) {
        // NativeActivity starts the Rust thread inside super.onCreate.
        accept(getIntent());
        super.onCreate(state);
    }

    @Override protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        accept(intent);
    }

    // Called by Rust after Playback.action is registered. Open the descriptor
    // on the player thread, outside this synchronized section.
    public synchronized Uri takeViewUri() {
        listening = true;
        Uri uri = pending;
        pending = null;
        return uri;
    }
}
