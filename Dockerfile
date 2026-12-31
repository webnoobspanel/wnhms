# The billing core. Build from the repository root:
#   docker build -t webnoobs .
#   docker run -p 8080:8080 -v webnoobs-data:/data -e BASE_URL=http://localhost:8080 -e TZ=Europe/Berlin webnoobs
# First admin: register in the browser, then
#   docker exec <container> webnoobs admin you@example.com
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p webnoobs

FROM debian:bookworm-slim
# tzdata: invoice dates follow the TZ variable (docker run -e TZ=Europe/Berlin).
RUN apt-get update && apt-get install -y --no-install-recommends tzdata && rm -rf /var/lib/apt/lists/* \
 && useradd --system --create-home --home-dir /data webnoobs
COPY --from=build /src/target/release/webnoobs /usr/local/bin/webnoobs
COPY templates /app/templates
COPY static /app/static
COPY themes /app/themes
COPY locales /app/locales
WORKDIR /app
USER webnoobs
ENV DATABASE_URL=sqlite:///data/webnoobs.db BIND=0.0.0.0:8080
VOLUME /data
EXPOSE 8080
CMD ["webnoobs"]
