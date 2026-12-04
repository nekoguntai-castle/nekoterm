# Throwaway SSH servers for the nekoterm-core integration tests.
# Stage 1: a tiny PAM module that asks a second question ("Verification code: ", echoed)
# so keyboard-interactive can be tested with several prompts and rounds.
FROM alpine:3.25 AS pam
RUN apk add --no-cache gcc musl-dev linux-pam-dev
COPY pam_prompt.c /pam_prompt.c
RUN gcc -shared -fPIC -o /pam_prompt.so /pam_prompt.c -lpam

# Throwaway SSH servers for the nekoterm-core integration tests.
FROM alpine:3.25
RUN apk add --no-cache openssh-server-pam openssh-sftp-server openssh-client linux-pam socat busybox-extras coreutils bash xauth xdpyinfo \
 && adduser -D -s /bin/ash tester \
 && echo 'tester:secret-pw' | chpasswd \
 && sed -i 's/^tester:!/tester:*/' /etc/shadow || true
COPY --from=pam /pam_prompt.so /usr/lib/security/pam_prompt.so
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
