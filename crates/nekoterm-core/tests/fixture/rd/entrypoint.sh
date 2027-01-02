#!/bin/bash
set -eu

mkdir -p /root/.vnc /tmp/.X11-unix /run/dbus /run/xrdp
chmod 1777 /tmp/.X11-unix

# VNC password for both TigerVNC and x11vnc: "tester"
printf 'tester\n' | vncpasswd -f > /root/.vnc/passwd
chmod 600 /root/.vnc/passwd
x11vnc -storepasswd tester /root/.vnc/x11vnc.passwd >/dev/null
chmod 600 /root/.vnc/x11vnc.passwd

# 1. Start TigerVNC on display :1 (port 5901)
Xvnc :1 \
  -rfbport 5901 \
  -geometry 800x600 \
  -depth 24 \
  -rfbauth /root/.vnc/passwd \
  -SecurityTypes VncAuth \
  -AlwaysShared \
  -AcceptSetDesktopSize=1 \
  -localhost=0 \
  -BlacklistThreshold=0 \
  -BlacklistTimeout=0 \
  -nolisten tcp \
  >/tmp/xvnc.log 2>&1 &

# 2. Start Xvfb on display :2 for x11vnc (port 5902); -noreset keeps the root pixmap after feh exits
Xvfb :2 -screen 0 800x600x24 -noreset -nolisten tcp >/tmp/xvfb.log 2>&1 &

# 3. Start Xvfb on display :5 for FreeRDP shadow (port 3390)
Xvfb :5 -screen 0 800x600x24 -noreset -nolisten tcp >/tmp/xvfb-shadow.log 2>&1 &

# Wait for all three X displays to accept connections
for _ in $(seq 1 50); do
  if [ -S /tmp/.X11-unix/X1 ] && [ -S /tmp/.X11-unix/X2 ] && [ -S /tmp/.X11-unix/X5 ]; then
    break
  fi
  sleep 0.1
done

# Paint the deterministic 800x600 test pattern onto all three root windows
DISPLAY=:1 feh --no-fehbg --bg-tile /opt/rd/pattern.png
DISPLAY=:2 feh --no-fehbg --bg-tile /opt/rd/pattern.png
DISPLAY=:5 feh --no-fehbg --bg-tile /opt/rd/pattern.png

# 4. Start x11vnc attached to display :2 on port 5902 (-nocursor keeps reference pixels exact)
x11vnc \
  -display :2 \
  -rfbport 5902 \
  -rfbauth /root/.vnc/x11vnc.passwd \
  -forever \
  -shared \
  -nocursor \
  -noxdamage \
  -noxfixes \
  -q \
  >/tmp/x11vnc.log 2>&1 &

# 5. Start D-Bus, xrdp-sesman, and xrdp on port 3389
rm -f /run/dbus/pid /run/xrdp/xrdp.pid /run/xrdp/xrdp-sesman.pid
dbus-daemon --system --fork
/usr/sbin/xrdp-sesman --nodaemon >/tmp/xrdp-sesman.log 2>&1 &
/usr/sbin/xrdp --nodaemon >/tmp/xrdp.log 2>&1 &

# 6. Start FreeRDP shadow attached to display :5 on port 3390 (TLS only, no auth)
( cd /root && HOME=/root DISPLAY=:5 exec freerdp-shadow-cli3 /port:3390 -auth -sec-nla >/tmp/freerdp-shadow.log 2>&1 ) &

wait -n
