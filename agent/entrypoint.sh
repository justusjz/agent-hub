# Agents rebuild their environment through three optional files in their home:
#   setup.sh   runs once in every new container (install packages here)
#   crontab    is installed on every start
#   start.sh   runs on every start (start long-running services here)
cd /home/agent
if [ -f setup.sh ] && [ ! -e /.setup-done ]; then
  bash setup.sh >setup.log 2>&1
fi
touch /.setup-done
crond
[ -f crontab ] && crontab crontab
[ -f start.sh ] && bash start.sh >start.log 2>&1 &
exec sleep infinity
