#!/bin/sh
# Entry point of the resilient fixture. /fixture (read-only) holds the generated keys.
set -e
mkdir -p /run/sshd /etc/fixture-ssh /home/tester/.ssh
cp /fixture/hostkeys/ssh_host_ed25519_key /etc/fixture-ssh/
chmod 600 /etc/fixture-ssh/ssh_host_ed25519_key
cp /fixture/authorized_keys /home/tester/.ssh/authorized_keys
chown -R tester:tester /home/tester/.ssh
chmod 700 /home/tester/.ssh
chmod 600 /home/tester/.ssh/authorized_keys
echo 'tester:secret-pw' | chpasswd
cat > /etc/ssh/sshd_config <<'CFG'
Port 22
HostKey /etc/fixture-ssh/ssh_host_ed25519_key
UsePAM yes
PasswordAuthentication yes
KbdInteractiveAuthentication no
PubkeyAuthentication yes
PermitRootLogin no
PrintMotd no
AllowTcpForwarding yes
PerSourcePenalties no
MaxStartups 200:30:400
Subsystem sftp /usr/lib/openssh/sftp-server
CFG
# No telemetry: the packaged default would report to the project's server.
cat > /etc/et.cfg <<'CFG'
[Networking]
port = 2022
[Debug]
verbose = 0
silent = 0
telemetry = false
logdirectory = /tmp
CFG
/usr/sbin/sshd -E /tmp/sshd.log
etserver --cfgfile=/etc/et.cfg >/tmp/etserver.out 2>&1 &
# The container ends after an hour even if nobody stops it.
( sleep 3600; kill 1 ) &
exec tail -f /dev/null
