# The home of one agent. Everything outside /home/agent is disposable.
FROM archlinux:base
RUN pacman -Syu --noconfirm --needed \
      git curl jq python openssh cronie tmux ripgrep less unzip which \
 && pacman -Scc --noconfirm
# cron and ssh ignore $HOME and look here instead.
RUN sed -i 's|^root:\(.*\):/root:|root:\1:/home/agent:|' /etc/passwd
ENV HOME=/home/agent LANG=C.UTF-8
WORKDIR /home/agent
COPY entrypoint.sh /entrypoint.sh
CMD ["bash", "/entrypoint.sh"]
