package id.penjaga;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.SharedPreferences;
import android.os.Bundle;
import android.text.InputType;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowManager;
import android.webkit.*;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.LinearLayout;

public class MainActivity extends Activity {
    private WebView web;
    private SharedPreferences prefs;
    private View full;

    @Override protected void onCreate(Bundle state) {
        super.onCreate(state);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        prefs = getSharedPreferences("penjaga", MODE_PRIVATE);
        web = new WebView(this);
        web.setFitsSystemWindows(true);
        setContentView(web);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setMediaPlaybackRequiresUserGesture(false);
        web.setWebViewClient(new WebViewClient() {
            @Override public void onReceivedHttpAuthRequest(WebView v, HttpAuthHandler h, String host, String realm) {
                String pass = prefs.getString("pass", null);
                if (pass != null && h.useHttpAuthUsernamePassword()) h.proceed("admin", pass);
                else askPassword(h);
            }
            @Override public void onReceivedError(WebView v, WebResourceRequest r, WebResourceError e) {
                if (r.isForMainFrame()) askAddress("Server tidak bisa dibuka");
            }
        });
        web.setWebChromeClient(new WebChromeClient() {
            @Override public void onShowCustomView(View view, CustomViewCallback cb) {
                full = view;
                ((FrameLayout) getWindow().getDecorView()).addView(view, new FrameLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));
            }
            @Override public void onHideCustomView() {
                if (full != null) ((FrameLayout) getWindow().getDecorView()).removeView(full);
                full = null;
            }
        });
        web.setDownloadListener((link, agent, disposition, mime, length) -> {
            android.app.DownloadManager.Request r = new android.app.DownloadManager.Request(android.net.Uri.parse(link));
            String auth = "admin:" + prefs.getString("pass", "");
            r.addRequestHeader("Authorization", "Basic " + android.util.Base64.encodeToString(auth.getBytes(), android.util.Base64.NO_WRAP));
            String name = URLUtil.guessFileName(link, disposition, mime);
            r.setNotificationVisibility(android.app.DownloadManager.Request.VISIBILITY_VISIBLE_NOTIFY_COMPLETED);
            if (android.os.Build.VERSION.SDK_INT >= 29) r.setDestinationInExternalPublicDir(android.os.Environment.DIRECTORY_DOWNLOADS, name);
            else r.setDestinationInExternalFilesDir(this, android.os.Environment.DIRECTORY_DOWNLOADS, name);
            ((android.app.DownloadManager) getSystemService(DOWNLOAD_SERVICE)).enqueue(r);
            android.widget.Toast.makeText(this, "Mengunduh " + name, android.widget.Toast.LENGTH_SHORT).show();
        });
        String url = prefs.getString("url", "");
        if (url.isEmpty()) askAddress("Alamat server"); else web.loadUrl(url);
    }

    private EditText field(String hint, int type) {
        EditText e = new EditText(this);
        e.setHint(hint);
        e.setInputType(type);
        return e;
    }

    private void askAddress(String title) {
        EditText input = field("http://172.16.144.60:8899", InputType.TYPE_TEXT_VARIATION_URI | InputType.TYPE_CLASS_TEXT);
        input.setText(prefs.getString("url", ""));
        new AlertDialog.Builder(this).setTitle(title).setView(input)
            .setPositiveButton("Buka", (d, w) -> {
                String url = input.getText().toString().trim();
                if (!url.startsWith("http")) url = "http://" + url;
                prefs.edit().putString("url", url).apply();
                web.loadUrl(url);
            }).show();
    }

    private void askPassword(HttpAuthHandler h) {
        LinearLayout box = new LinearLayout(this);
        box.setOrientation(LinearLayout.VERTICAL);
        EditText pass = field("Password admin", InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD);
        box.addView(pass);
        new AlertDialog.Builder(this).setTitle("Login RustCCTVWatch").setView(box).setCancelable(false)
            .setPositiveButton("Masuk", (d, w) -> {
                String p = pass.getText().toString();
                prefs.edit().putString("pass", p).apply();
                h.proceed("admin", p);
            })
            .setNegativeButton("Ganti alamat", (d, w) -> { h.cancel(); askAddress("Alamat server"); })
            .show();
    }

    @Override public void onBackPressed() {
        new AlertDialog.Builder(this).setTitle("RustCCTVWatch")
            .setPositiveButton("Keluar", (d, w) -> finish())
            .setNeutralButton("Ganti alamat", (d, w) -> askAddress("Alamat server"))
            .setNegativeButton("Batal", null).show();
    }
}
