# Runs commands inside an agent's container. Arguments: start|watch|kill, and the task's number.
# A task N consists of these files: N (its output), N.sh, N.pid, N.code (after it ended by itself)
# and N.lock, which is locked as long as the task runs, whatever happens to it.
mkdir -p /tmp/tasks
cd /tmp/tasks || exit
n=$2

# Prints one line for the hub, "running <pid>", "ended <code>", "killed" or "lost", and then the output.
report() {
  if [ ! -e $n.lock ]; then
    echo lost
    return
  elif ! flock -s -n $n.lock true; then
    echo "running $(cat $n.pid)"
  elif [ -e $n.code ]; then
    echo "ended $(cat $n.code)"
  else
    echo killed
  fi
  size=$(stat -c %s $n)
  if [ $size -gt $(($1 * 2)) ]; then
    head -c $1 $n
    printf '\n[... %s bytes left out, everything is in /tmp/tasks/%s ...]\n' $((size - $1 * 2)) $n
    tail -c $1 $n
  else
    cat $n
  fi
}

case $1 in
start)
  find . -type f -mtime +7 -delete
  cat >$n.sh # the command comes through stdin, because arguments have a maximum length
  : >$n
  exec 9>$n.lock
  flock 9
  # Its own process group, so that it can be killed as a whole. It inherits the lock, the command doesn't.
  setsid bash -c 'cd; bash /tmp/tasks/$0.sh >/tmp/tasks/$0 2>&1 9>&-; echo $? >/tmp/tasks/$0.code' $n </dev/null >/dev/null 2>&1 &
  echo $! >$n.pid
  exec 9>&-
  flock -s -w 5 $n.lock true
  report 15000
  # A complete result needs no file.
  [ -e $n.code ] && [ $size -le 30000 ] && rm -f $n $n.*
  ;;
watch)
  [ -e $n.lock ] && flock -s $n.lock true
  report 1500
  ;;
kill)
  [ -e $n.pid ] && ! flock -s -n $n.lock true && kill -- -$(cat $n.pid)
  ;;
esac
exit 0
