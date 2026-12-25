# The home of one agent. Everything outside /home/agent is disposable.
FROM archlinux:base
RUN pacman -Syu --noconfirm --needed \
      git curl jq python openssh cronie tmux ripgrep less unzip which \
 && pacman -Scc --noconfirm
ENV HOME=/home/agent LANG=C.UTF-8
WORKDIR /home/agent
COPY entrypoint.sh /entrypoint.sh
CMD ["bash", "/entrypoint.sh"]
