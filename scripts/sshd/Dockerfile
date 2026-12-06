# sshd for the SSH tunnel tests: user `siesta`, public key only, TCP forwarding on. Test use only.
FROM alpine:3.20
RUN apk add --no-cache openssh-server \
    && adduser -D -s /bin/sh siesta \
    && echo "siesta:$(head -c 24 /dev/urandom | base64)" | chpasswd \
    && mkdir -p /home/siesta/.ssh \
    && ssh-keygen -A
COPY authorized_keys /home/siesta/.ssh/authorized_keys
RUN chown -R siesta:siesta /home/siesta/.ssh && chmod 700 /home/siesta/.ssh && chmod 600 /home/siesta/.ssh/authorized_keys \
    && printf 'PasswordAuthentication no\nKbdInteractiveAuthentication no\nPubkeyAuthentication yes\nAllowTcpForwarding yes\nAllowUsers siesta\n' > /etc/ssh/sshd_config.d/siesta.conf
EXPOSE 22
CMD ["/usr/sbin/sshd", "-D", "-e"]
