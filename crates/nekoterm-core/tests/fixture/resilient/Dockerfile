# Throwaway Mosh and Eternal Terminal server for the tests (tests/resilient_*.rs, scripts/e2e-resilient.sh).
# Debian 13 with sshd, mosh 1.4.0 and Eternal Terminal 7.1.1 from its project's apt repository, whose signing key is
# checked against a pinned SHA-256 before apt may use it.
FROM debian:trixie-slim
ARG ET_KEY_SHA256=bcc8b1fb4caa1ba935a2f30f0a51866f607d6f5efe77d8d9e70a87f5919e8b3a
ARG ET_VERSION=7.1.1-trixie1
RUN apt-get update -qq \
 && apt-get install -qq -y --no-install-recommends ca-certificates curl >/dev/null \
 && curl -fsSL https://github.com/MisterTea/debian-et/raw/master/et.gpg -o /usr/share/keyrings/et.gpg \
 && echo "$ET_KEY_SHA256  /usr/share/keyrings/et.gpg" | sha256sum -c - \
 && echo "deb [signed-by=/usr/share/keyrings/et.gpg] https://mistertea.github.io/debian-et/debian-source/ trixie main" > /etc/apt/sources.list.d/et.list \
 && apt-get update -qq \
 && apt-get install -qq -y --no-install-recommends openssh-server openssh-sftp-server "mosh=1.4.0*" "et=$ET_VERSION" procps vim-tiny >/dev/null \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/bash tester
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
