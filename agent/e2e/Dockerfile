# End-to-end test of webnoobs-agent against real nginx, PHP-FPM, MariaDB, Postfix and Dovecot (certbot is faked).
# From the repository root:  docker build -f agent/e2e/Dockerfile -t webnoobs-agent-e2e . && docker run --rm webnoobs-agent-e2e
# With `docker run --rm --privileged ...` it also tests disk quotas, on a filesystem in a file.
FROM rust:1-bookworm
RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends nginx php-fpm php-mysql mariadb-server curl openssl procps quota cron \
    postfix dovecot-imapd dovecot-lmtpd ssl-cert openssh-server openssh-client \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY agent agent
# The workspace root is the billing core; cargo needs its sources present to load the workspace.
COPY src src
COPY migrations migrations
RUN cargo build --release -p webnoobs-agent \
 && install -m 755 agent/e2e/fake-certbot.sh /usr/local/bin/certbot
CMD ["sh", "agent/e2e/run.sh"]
