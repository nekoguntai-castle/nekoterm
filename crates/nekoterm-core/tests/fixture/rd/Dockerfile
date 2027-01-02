# Throwaway TigerVNC + x11vnc servers for nekoterm-core's real-server VNC integration tests
# (tests/vnc_real.rs) and rdbench benchmarks.
FROM debian:trixie-slim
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
 >/dev/null \
 && rm -rf /var/lib/apt/lists/*
COPY pattern.py /opt/rd/pattern.py
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /opt/rd/pattern.py /entrypoint.sh \
 && python3 /opt/rd/pattern.py
EXPOSE 5901 5902
ENTRYPOINT ["/entrypoint.sh"]
