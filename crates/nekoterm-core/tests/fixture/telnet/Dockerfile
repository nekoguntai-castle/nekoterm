# A throwaway telnet server (busybox telnetd) for the nekoterm-core telnet integration tests.
FROM alpine:3.25
RUN apk add --no-cache busybox-extras coreutils bash \
 && adduser -D -s /bin/bash tester \
 && echo 'tester:secret-pw' | chpasswd
EXPOSE 23
# -F foreground, -l login program. busybox telnetd negotiates ECHO, SGA, NAWS and TTYPE.
CMD ["busybox-extras", "telnetd", "-F", "-p", "23", "-l", "/bin/login"]
