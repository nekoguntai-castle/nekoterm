# Throwaway TigerVNC + x11vnc + xrdp + FreeRDP shadow servers for nekoterm-core's real-server
# remote desktop integration tests (tests/vnc_real.rs, tests/rdp_real.rs), E2E GUI tests, and
# rdbench benchmarks.
FROM debian:trixie-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq \
 && apt-get install -qq -y --no-install-recommends \
      tigervnc-standalone-server \
      tigervnc-tools \
      x11vnc \
      xvfb \
      xauth \
      feh \
      python3 \
      python3-pil \
      procps \
      xrdp \
      xorgxrdp \
      dbus \
      dbus-x11 \
      freerdp3-shadow-x11 \
      openssl \
 >/dev/null \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/bash tester \
 && echo 'tester:tester' | chpasswd \
 && usermod -aG ssl-cert xrdp \
 && if [ ! -s /etc/xrdp/cert.pem ] || [ ! -s /etc/xrdp/key.pem ]; then \
      openssl req -x509 -newkey rsa:2048 -nodes \
        -keyout /etc/xrdp/key.pem -out /etc/xrdp/cert.pem \
        -days 365 -subj '/CN=localhost' >/dev/null 2>&1 \
      && chown xrdp:xrdp /etc/xrdp/key.pem /etc/xrdp/cert.pem \
      && chmod 600 /etc/xrdp/key.pem; \
    fi \
 && printf '#!/bin/sh\nfeh --no-fehbg --bg-tile /opt/rd/pattern.png\nexec sleep infinity\n' > /home/tester/.xsession \
 && chown tester:tester /home/tester/.xsession \
 && chmod +x /home/tester/.xsession
COPY pattern.py /opt/rd/pattern.py
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /opt/rd/pattern.py /entrypoint.sh \
 && python3 /opt/rd/pattern.py
EXPOSE 5901 5902 3389 3390
ENTRYPOINT ["/entrypoint.sh"]
