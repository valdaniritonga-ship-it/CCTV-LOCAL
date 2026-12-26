FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /src/target/release/penjaga /usr/local/bin/penjaga
COPY static ./static
ADD https://cdnjs.cloudflare.com/ajax/libs/hls.js/1.5.13/hls.min.js /app/static/hls.min.js
ADD https://github.com/atomashpolskiy/rustface/raw/master/model/seeta_fd_frontal_v1.0.bin /app/face.bin
CMD ["penjaga"]
