# RustCCTVWatch
Jalankan:  NVR_PASSWORD='ganti-ini' docker compose up -d --build
Buka http://IP-SERVER:8095 (user: admin). Log: docker compose logs -f
Video harus H.264 (bukan H.265/H.264+). Audio belum direkam.
Jangan buka port ini ke internet (belum HTTPS). Password kamera tersimpan polos di data/cameras.json.
