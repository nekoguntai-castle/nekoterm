# Throwaway host with the in-band transfer tools for the nekoterm-core inband tests:
# lrzsz (rz/sz/rx/sx/rb/sb), the trzsz reference tools (trz/tsz, Python package) and an sshd, so
# the same tools can be driven over a local PTY (docker exec -t) and over SSH.
FROM debian:stable-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server lrzsz python3 python3-pip bash coreutils procps ca-certificates \
 && pip install --no-cache-dir --break-system-packages trzsz \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/bash tester \
 && echo 'tester:secret-pw' | chpasswd \
 && mkdir -p /run/sshd /etc/ssh/sshd_config.d /home/tester/work \
 && ssh-keygen -A \
 && printf 'Port 22\nUsePAM no\nPasswordAuthentication yes\nPermitRootLogin no\nPrintMotd no\nPrintLastLog no\nMaxSessions 100\nMaxStartups 200:30:400\nClientAliveInterval 0\n' > /etc/ssh/sshd_config.d/inband.conf \
 && chown tester /home/tester/work
EXPOSE 22
CMD ["/usr/sbin/sshd", "-D", "-e"]
