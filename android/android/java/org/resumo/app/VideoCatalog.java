package org.resumo.app;

import android.content.ContentResolver;
import android.content.ContentUris;
import android.content.Context;
import android.database.Cursor;
import android.graphics.Bitmap;
import android.media.ThumbnailUtils;
import android.os.Build;
import android.provider.MediaStore;
import android.util.Size;
import org.json.JSONArray;

// One instance per open tab. All calls run on the same background thread.
public final class VideoCatalog {
    private final ContentResolver resolver;
    private Cursor cursor;

    public VideoCatalog(Context context) {
        resolver = context.getContentResolver();
        // Keep local paths for libVLC, resume positions and sidecar subtitles.
        String[] columns = {"_id", "_data", "duration", "_size"};
        String filter = "_size > 0";
        if (Build.VERSION.SDK_INT >= 29) filter += " AND is_pending = 0";
        if (Build.VERSION.SDK_INT >= 30) filter += " AND is_trashed = 0";
        cursor = resolver.query(MediaStore.Video.Media.EXTERNAL_CONTENT_URI, columns,
                filter, null, "date_added DESC, _id DESC");
        if (cursor == null) throw new IllegalStateException("MediaStore query failed");
    }

    // Bound the amount of data marshalled across JNI, even for large libraries.
    public String nextPage() {
        if (cursor == null) return null;
        try {
            JSONArray page = new JSONArray();
            while (page.length() < 128) {
                if (!cursor.moveToNext()) {
                    close();
                    break;
                }
                String path = cursor.getString(1);
                if (path == null || !path.startsWith("/")) continue;
                page.put(new JSONArray().put(cursor.getLong(0)).put(path)
                        .put(cursor.getLong(2)).put(cursor.getLong(3)));
            }
            return page.length() == 0 ? null : page.toString();
        } catch (RuntimeException e) {
            close();
            throw e;
        }
    }

    public void close() {
        if (cursor != null) cursor.close();
        cursor = null;
    }

    public byte[] preview(long id) {
        if (Build.VERSION.SDK_INT < 29) return null;
        Bitmap image = null, crop = null;
        try {
            image = resolver.loadThumbnail(ContentUris.withAppendedId(
                    MediaStore.Video.Media.EXTERNAL_CONTENT_URI, id), new Size(160, 96), null);
            crop = ThumbnailUtils.extractThumbnail(image, 160, 96);
            int[] pixels = new int[160 * 96];
            crop.getPixels(pixels, 0, 160, 0, 0, 160, 96);
            byte[] rgb = new byte[pixels.length * 3];
            int i = 0;
            for (int c : pixels) {
                rgb[i++] = (byte)(c >> 16);
                rgb[i++] = (byte)(c >> 8);
                rgb[i++] = (byte)c;
            }
            return rgb;
        } catch (java.io.IOException | RuntimeException unavailable) {
            return null;
        } finally {
            if (crop != null && crop != image) crop.recycle();
            if (image != null) image.recycle();
        }
    }
}
