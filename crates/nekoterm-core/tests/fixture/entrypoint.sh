#!/bin/sh
# Container entry point. /fixture (read-only) holds the generated keys and
# configs; copy what sshd is picky about, then start the daemons.
set -e
mkdir -p /home/tester/.ssh /run/sshd /srv/www
cp /fixture/authorized_keys /home/tester/.ssh/authorized_keys
chown -R tester:tester /home/tester/.ssh && chmod 700 /home/tester/.ssh && chmod 600 /home/tester/.ssh/authorized_keys
mkdir -p /etc/fixture-ssh
for f in /fixture/hostkeys/*; do
  [ -e "$f" ] || continue
  cp "$f" /etc/fixture-ssh/
done
for f in /etc/fixture-ssh/*_key; do
  [ -e "$f" ] || continue
  chmod 600 "$f"
done
if [ -f /fixture/ca.pub ]; then
  cp /fixture/ca.pub /etc/fixture-ssh/ca.pub
fi
# Unlock the account (password auth) and set the password.
echo 'tester:secret-pw' | chpasswd
# Alpine 3.25 ships PAM's configs in /usr/lib/pam.d and no /etc/pam.d; /etc/pam.d/sshd still wins over them.
mkdir -p /etc/pam.d
# PAM: keyboard-interactive. The default stack prompts once ("Password:").
# With MULTI_PROMPT=1 the stack asks for the password and then a verification code (424242), to exercise multi-round auth.
if [ "${MULTI_PROMPT:-0}" = 1 ]; then
  printf 'auth required pam_unix.so\nauth required pam_prompt.so\naccount required pam_permit.so\nsession required pam_permit.so\n' > /etc/pam.d/sshd
else
  printf 'auth required pam_unix.so\naccount required pam_permit.so\nsession required pam_permit.so\n' > /etc/pam.d/sshd
fi
echo "hello from the fixture web server" > /srv/www/index.html
if [ "${SKIP_FLOOD:-0}" = 1 ]; then
  : > /srv/flood.sha256
else
  head -c 104857600 /dev/urandom > /srv/flood.bin
  sha256sum /srv/flood.bin | cut -d' ' -f1 > /srv/flood.sha256
  # 9001: streams the 100 MB flood file to whoever connects (a forward target that can fill windows).
  socat TCP-LISTEN:9001,bind=127.0.0.1,fork,reuseaddr EXEC:"cat /srv/flood.bin" &
fi
httpd -f -p 127.0.0.1:8080 -h /srv/www &
socat TCP-LISTEN:9000,bind=127.0.0.1,fork,reuseaddr EXEC:cat &
for cfg in /fixture/sshd_*.conf; do
  [ -e "$cfg" ] || continue
  /usr/sbin/sshd.pam -f "$cfg" -E "/tmp/$(basename "$cfg").log"
done
# Safety net: the container removes itself after an hour even if nobody stops it.
( sleep 3600; kill 1 ) &
exec tail -f /dev/null
