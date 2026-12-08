package dev.gpui.mobile;

import android.Manifest;
import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.BroadcastReceiver;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.database.Cursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.provider.MediaStore;
import android.text.format.Formatter;

import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * Received files: saved into Downloads/Aurora through MediaStore, and asked
 * about through a notification while the app is not on screen. Runs in the
 * engine process (":engine").
 */
public final class AuroraFiles {
    private static final String CHANNEL = "files";
    private static final String FOLDER = "Download/Aurora";
    private static final String ACTION = "dev.gpui.mobile.FILE_DECISION";
    private static final String EXTRA_ID = "id";
    private static final String EXTRA_ACCEPT = "accept";
    /** Offer notifications use ids from here on, away from the service's */
    private static final int BASE_ID = 0x5000;

    private AuroraFiles() {}

    /**
     * The notification permission, asked once on first run: incoming files
     * are asked about through notifications while the app is closed.
     */
    public static void askNotifications(Activity activity) {
        SharedPreferences prefs = activity.getSharedPreferences("aurora", Context.MODE_PRIVATE);
        if (prefs.getBoolean("askedNotifications", false)) {
            return;
        }
        prefs.edit().putBoolean("askedNotifications", true).apply();
        if (activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS)
                != PackageManager.PERMISSION_GRANTED) {
            activity.runOnUiThread(() -> activity.requestPermissions(
                    new String[] {Manifest.permission.POST_NOTIFICATIONS}, 0x5001));
        }
    }

    /**
     * Lets the user pick a document to send. Blocks until picked; call off
     * the UI thread. Keeps a read grant so the engine process can open the
     * document ({@link #openFd} gives it back), and returns its URI, or null
     * when cancelled.
     */
    public static String pickFile(Activity activity) {
        String uri = GpuiFilePicker.openFile(activity, "*/*");
        if (uri == null) {
            return null;
        }
        try {
            activity.getContentResolver().takePersistableUriPermission(
                    Uri.parse(uri), Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } catch (SecurityException e) {
            // a provider without persistable grants: the temporary one may do
        }
        return uri;
    }

    /** The document's display name and size in bytes ("" when unknown). */
    public static String[] describe(Context context, String uri) {
        String name = "file";
        String size = "";
        try (Cursor c = context.getContentResolver().query(Uri.parse(uri),
                new String[] {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE},
                null, null, null)) {
            if (c != null && c.moveToFirst()) {
                if (!c.isNull(0)) {
                    name = c.getString(0);
                }
                if (!c.isNull(1)) {
                    size = Long.toString(c.getLong(1));
                }
            }
        }
        return new String[] {name, size};
    }

    /**
     * Opens the document for reading and hands the descriptor to the caller,
     * who closes it. The read grant {@link #pickFile} kept is no longer
     * needed then.
     */
    public static int openFd(Context context, String uri) throws IOException {
        Uri parsed = Uri.parse(uri);
        ContentResolver resolver = context.getContentResolver();
        ParcelFileDescriptor pfd = resolver.openFileDescriptor(parsed, "r");
        if (pfd == null) {
            throw new IOException("cannot open " + uri);
        }
        try {
            resolver.releasePersistableUriPermission(parsed, Intent.FLAG_GRANT_READ_URI_PERMISSION);
        } catch (SecurityException e) {
            // there was none to give back
        }
        return pfd.detachFd();
    }

    /** Accept or Decline from the notification. */
    public static native void nativeDecide(long id, boolean accept);

    /**
     * Copies the verified file at {@code path} into Downloads/Aurora and
     * deletes it; returns where it went, as the Files app shows it.
     */
    public static String saveToDownloads(Context context, String path, String name)
            throws IOException {
        ContentResolver resolver = context.getContentResolver();
        ContentValues values = new ContentValues();
        values.put(MediaStore.Downloads.DISPLAY_NAME, name);
        values.put(MediaStore.Downloads.RELATIVE_PATH, FOLDER);
        values.put(MediaStore.Downloads.IS_PENDING, 1);
        Uri uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values);
        if (uri == null) {
            throw new IOException("cannot create " + name + " in Downloads");
        }
        try (InputStream in = new FileInputStream(path);
                OutputStream out = resolver.openOutputStream(uri)) {
            if (out == null) {
                throw new IOException("cannot write " + name);
            }
            byte[] buf = new byte[256 * 1024];
            for (int n; (n = in.read(buf)) > 0; ) {
                out.write(buf, 0, n);
            }
        } catch (IOException e) {
            resolver.delete(uri, null, null);
            throw e;
        }
        values.clear();
        values.put(MediaStore.Downloads.IS_PENDING, 0);
        resolver.update(uri, values, null, null);
        new File(path).delete();
        // MediaStore renames on a clash: report the name it chose
        String saved = name;
        try (Cursor c = resolver.query(uri,
                new String[] {MediaStore.Downloads.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst()) {
                saved = c.getString(0);
            }
        }
        return FOLDER + "/" + saved;
    }

    /** Asks about an incoming file; tapping it opens the app's own prompt. */
    public static void showOffer(Context context, long id, String device, String name, long size) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        manager.createNotificationChannel(new NotificationChannel(
                CHANNEL, "Incoming files", NotificationManager.IMPORTANCE_HIGH));
        Intent open = context.getPackageManager()
                .getLaunchIntentForPackage(context.getPackageName());
        Notification notification = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(context.getApplicationInfo().icon)
                .setContentTitle(device + " wants to send a file")
                .setContentText(name + " (" + Formatter.formatShortFileSize(context, size) + ")")
                .setContentIntent(PendingIntent.getActivity(context, (int) id, open,
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT))
                .addAction(new Notification.Action.Builder(null, "Decline",
                        decision(context, id, false)).build())
                .addAction(new Notification.Action.Builder(null, "Accept",
                        decision(context, id, true)).build())
                .setAutoCancel(true)
                .build();
        manager.notify(BASE_ID + (int) id, notification);
    }

    /** The offer was answered or withdrawn. */
    public static void cancelOffer(Context context, long id) {
        context.getSystemService(NotificationManager.class).cancel(BASE_ID + (int) id);
    }

    private static PendingIntent decision(Context context, long id, boolean accept) {
        Intent intent = new Intent(context, Decision.class)
                .setAction(ACTION)
                .putExtra(EXTRA_ID, id)
                .putExtra(EXTRA_ACCEPT, accept);
        // distinct request codes keep Accept and Decline apart
        int code = (int) (id * 2 + (accept ? 1 : 0));
        return PendingIntent.getBroadcast(context, code, intent,
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
    }

    /** Receives the notification's buttons, in the engine process. */
    public static final class Decision extends BroadcastReceiver {
        @Override
        public void onReceive(Context context, Intent intent) {
            if (!ACTION.equals(intent.getAction())) {
                return;
            }
            long id = intent.getLongExtra(EXTRA_ID, -1);
            cancelOffer(context, id);
            try {
                nativeDecide(id, intent.getBooleanExtra(EXTRA_ACCEPT, false));
            } catch (UnsatisfiedLinkError e) {
                // the engine process restarted: the offer is gone with it
            }
        }
    }
}
