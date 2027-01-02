#!/bin/sh
# Runs inside the e2e container: starts nginx, PHP-FPM, MariaDB and the agent, then plays a service's life.
set -eu

PHPV=$(ls /etc/php | head -1)
mkdir -p /run/php
"php-fpm$PHPV" --daemonize
nginx
service mariadb start >/dev/null
cron
# SFTP, set up the way the README tells admins to.
mkdir -p /run/sshd
ssh-keygen -A >/dev/null
printf 'Match Group webnoobs\n    ForceCommand internal-sftp\n    AllowTcpForwarding no\n    AllowStreamLocalForwarding no\n    X11Forwarding no\n    PermitTunnel no\n    PasswordAuthentication yes\n' >> /etc/ssh/sshd_config
/usr/sbin/sshd
# Mail, set up the way the README tells admins to.
[ -f /etc/postfix/main.cf ] || cp /usr/share/postfix/main.cf.debian /etc/postfix/main.cf
newaliases
# A server set up before the tables were closed has world-readable .db files; setting up again closes them.
mkdir -p /etc/webnoobs-mail && : > /etc/webnoobs-mail/mailboxes && chmod 644 /etc/webnoobs-mail/mailboxes && postmap /etc/webnoobs-mail/mailboxes
sh agent/mail/setup.sh
[ "$(stat -c %a /etc/webnoobs-mail/mailboxes.db)" = 640 ] || { echo "FAIL: setting up again left mailboxes.db readable"; exit 1; } # "fail" is defined further down
postconf -e maillog_file=/var/log/postfix.log
service postfix start >/dev/null
dovecot
export MAIL_DIR=/etc/webnoobs-mail
export MAIL_UPDATE="postmap /etc/webnoobs-mail/mailboxes /etc/webnoobs-mail/domains /etc/webnoobs-mail/forwards"
# DNS for the test: the TXT records of a name are the lines of /tmp/txt/<name>.
mkdir -p /tmp/txt
export TXT_LOOKUP="sh -c 'cat /tmp/txt/\$0 2>/dev/null'"
proof() { printf '"webnoobs-verify=wn%s"\n' "$1" > "/tmp/txt/_webnoobs.$2"; }

# Disk quotas need a filesystem of our own, which needs a privileged container.
if dd if=/dev/zero of=/quota.img bs=1M count=128 2>/dev/null && mkfs.ext4 -q -O quota /quota.img \
    && mount -o loop,usrquota /quota.img /var/www 2>/dev/null; then
    export QUOTA_FILESYSTEM=/var/www
fi

export AGENT_SECRET="$(openssl rand -hex 32)"
export PHP_POOL_DIR="/etc/php/$PHPV/fpm/pool.d"
export NGINX_RELOAD="nginx -s reload"
export PHP_RELOAD="kill -USR2 \$(cat /run/php/php$PHPV-fpm.pid)"
export MYSQL="mariadb"
export CERTBOT_EMAIL="admin@example.net"
export HTTP2=listen
export AGENT_STEP_SECONDS=15
/src/target/release/webnoobs-agent &
sleep 1

# call <action> <service id> <label> [secret] -> prints body, then the HTTP status on its own line
call() {
    body="{\"action\":\"$1\",\"service\":{\"service_id\":$2,\"module\":\"http:panel\",\"client_id\":1,\"client_email\":\"a@b.c\",\"client_name\":\"A\",\"product\":\"Web\",\"label\":\"$3\",\"config\":${CONFIG:-{\}},\"data\":${DATA:-{\}},\"custom_action\":\"${CA:-}\",\"custom_input\":\"${CI:-}\"}}"
    t=$(date +%s)
    sig=$(printf '%s.%s' "$t" "$body" | openssl dgst -sha256 -hmac "${4:-$AGENT_SECRET}" -r | cut -d' ' -f1)
    curl -s -w '\n%{http_code}\n' -H "X-Webnoobs-Signature: t=$t,v1=$sig" -d "$body" http://127.0.0.1:8090/
}
# site: over HTTPS (the fake certbot's certificate is self-signed, hence -k); plain: over HTTP
site() { sleep 1; curl -sk -o /tmp/out -w '%{http_code}' --resolve "$1:443:127.0.0.1" "https://$1$2"; }
plain() { sleep 1; curl -s -o /tmp/out -w '%{http_code}' -H "Host: $1" "http://127.0.0.1$2"; }
field() { printf '%s' "$1" | sed -n "s/.*\"$2\":\"\([^\"]*\)\".*/\1/p"; }
db() { mariadb -u "$1" -p"$2" "$3" -e 'SELECT 1' >/dev/null 2>&1 && echo db-ok || echo db-denied; }
fail() { echo "FAIL: $*"; tail -n 15 /var/log/postfix.log 2>/dev/null; doveadm log errors 2>/dev/null | tail -n 5; exit 1; }
expect() { # expect <description> <actual> <wanted substring>
    case "$2" in *"$3"*) echo "ok: $1" ;; *) fail "$1: got '$2', wanted '$3'" ;; esac
}

expect "unsigned request is refused" "$(call create 7 example.org wrong-secret)" "401"
created=$(call create 7 example.org)
expect "create" "$created" '"User":"wn7"'
expect "site is served over HTTPS" "$(site example.org /; cat /tmp/out)" "coming soon"
expect "HTTP redirects to HTTPS" "$(plain example.org /)" "301"
# The check's files live in root's own folder: certbot runs as root and must not create anything
# in a folder where the client can plant links. A link in the site's folder changes nothing.
expect "certificate checks are answered from root's own folder" "$(stat -c '%U' /var/lib/webnoobs/acme)" "root"
[ -e /var/www/wn7/public/.well-known ] && fail "the certificate check wrote into the site's folder"
expect "the site speaks HTTP/2" "$(sleep 1; curl -sk -o /dev/null -w '%{http_version}' --resolve example.org:443:127.0.0.1 https://example.org/)" "2"
expect "an address that is no file is a 404 without an index.php" "$(site example.org /blog/hello)" "404"
echo '<?php echo "front:" . $_SERVER["REQUEST_URI"] . ":" . ($_FILES["f"]["size"] ?? "-");' > /var/www/wn7/public/front.php
mv /var/www/wn7/public/front.php /var/www/wn7/public/index.php && chown wn7:wn7 /var/www/wn7/public/index.php
expect "with one, a CMS's own addresses reach it" "$(site example.org '/blog/hello?x=1'; cat /tmp/out)" "front:/blog/hello?x=1:-"
head -c 3000000 /dev/zero > /tmp/big
expect "a 3 MB upload arrives" "$(sleep 1; curl -sk --resolve example.org:443:127.0.0.1 -F f=@/tmp/big https://example.org/index.php)" "front:/index.php:3000000"
rm /var/www/wn7/public/index.php /tmp/big
mkdir -p /var/www/wn7/public/.git /var/www/wn7/public/.well-known
echo "DB_PASSWORD=x" | tee /var/www/wn7/public/.env /var/www/wn7/public/.git/config /var/www/wn7/public/.well-known/security.txt > /var/www/wn7/public/.hidden.php
chown -R wn7:wn7 /var/www/wn7/public
for hidden in /.env /.git/config /.hidden.php; do expect "hidden file $hidden is not handed out" "$(site example.org $hidden)" "404"; done
expect ".well-known stays public" "$(site example.org /.well-known/security.txt; cat /tmp/out)" "200DB_PASSWORD"
rm -r /var/www/wn7/public/.env /var/www/wn7/public/.git /var/www/wn7/public/.hidden.php /var/www/wn7/public/.well-known
expect "certificate is for the domain" "$(openssl x509 -noout -subject -in /etc/letsencrypt/live/example.org/fullchain.pem)" "example.org"
DBPW=$(field "$created" "Database password")
expect "database works" "$(db wn7 "$DBPW" wn7)" "db-ok"
expect "home is private" "$(stat -c %a /var/www/wn7)" "750"

echo '<?php echo "php-as-" . posix_getpwuid(posix_geteuid())["name"];' > /var/www/wn7/public/who.php
echo '<?php echo "db-password";' > /var/www/wn7/public/secret.php
chown wn7:wn7 /var/www/wn7/public/*.php
chmod 640 /var/www/wn7/public/secret.php
expect "PHP runs as the account" "$(site example.org /who.php; cat /tmp/out)" "php-as-wn7"
# PHP errors land in a log in the account, which its owner can read; visitors do not see them.
echo '<?php error_log("boom-e2e"); no_such_function();' > /var/www/wn7/public/broken.php
site example.org /broken.php >/dev/null
grep -q "boom-e2e" /tmp/out && fail "the error was shown to the visitor"
expect "PHP errors are logged in the account" "$(cat /var/www/wn7/php-error.log 2>&1)" "boom-e2e"
expect "the fatal error is in the log too" "$(cat /var/www/wn7/php-error.log)" "no_such_function"
expect "the log belongs to the account" "$(stat -c '%U' /var/www/wn7/php-error.log)" "wn7"
rm /var/www/wn7/public/broken.php

created8=$(call create 8 other.org)
expect "second account" "$created8" '"User":"wn8"'
expect "accounts can't use each other's database" "$(db wn8 "$(field "$created8" "Database password")" wn7)" "db-denied"
echo "<?php try { new mysqli('localhost', 'wn8', '$(field "$created8" "Database password")', 'wn8'); echo 'php-db-ok'; } catch (Exception \$e) { echo 'php-db-fail'; }" > /var/www/wn8/public/db.php
chown wn8:wn8 /var/www/wn8/public/db.php
expect "PHP reaches its database" "$(site other.org /db.php; cat /tmp/out)" "php-db-ok"
echo '<?php echo @file_get_contents("/var/www/wn7/public/secret.php") === false ? "denied" : "LEAK";' > /var/www/wn8/public/spy.php
chown wn8:wn8 /var/www/wn8/public/spy.php
expect "accounts can't read each other" "$(site other.org /spy.php; cat /tmp/out)" "denied"
# Nor through temporary files: each account's PHP has its own folder for them, and no way into /tmp.
echo '<?php echo sys_get_temp_dir(), ":", @file_put_contents("/tmp/shared-probe", "x") === false ? "no-tmp" : "SHARED", ":", file_put_contents(tempnam(sys_get_temp_dir(), "t"), "x") === 1 ? "own-ok" : "own-fails";' > /var/www/wn8/public/tmp.php
chown wn8:wn8 /var/www/wn8/public/tmp.php
expect "PHP's temporary files stay in the account" "$(site other.org /tmp.php; cat /tmp/out)" "/var/www/wn8/tmp:no-tmp:own-ok"
rm -f /var/www/wn8/public/tmp.php /var/www/wn8/tmp/t*
# An account cannot fill the server with programs: past its limit, starting one more fails.
runuser -u wn8 -- sh -c 'i=0; while [ $i -lt 1100 ]; do sleep 60 & i=$((i+1)); done 2>/dev/null; wait' >/dev/null 2>&1 &
sleep 3
RUNNING=$(pgrep -u wn8 -c sleep || true)
pkill -KILL -u wn8 sleep || true
[ "$RUNNING" -gt 500 ] && [ "$RUNNING" -le 1000 ] || fail "an account started $RUNNING programs at once; its limit is 1000"
echo "ok: an account's programs are limited ($RUNNING of 1100 started)"
# Nor through PHP's cache of compiled scripts, which all accounts share: once a visitor made PHP
# compile wn7's file, wn8 including it must not get the cached copy, and wn8 has no say over the cache.
cat > /var/www/wn8/public/cache.php <<'PHP'
<?php @include "/var/www/wn7/public/secret.php";
echo " reset:", (function_exists("opcache_reset") && @opcache_reset()) ? "yes" : "no";
echo " status:", (function_exists("opcache_get_status") && is_array(@opcache_get_status())) ? "yes" : "no";
PHP
chown wn8:wn8 /var/www/wn8/public/cache.php
site example.org /secret.php >/dev/null
cached=$(curl -sk --resolve "other.org:443:127.0.0.1" "https://other.org/cache.php")
case "$cached" in *db-password*) fail "an account read another's PHP file from the shared cache: $cached" ;; esac
expect "an account cannot empty or list the shared PHP cache" "$cached" "reset:no status:no"
# Nor through the web server, which may read every account's files: a link to another account's file is not served.
echo secret8 > /var/www/wn8/public/secret.txt; chown wn8: /var/www/wn8/public/secret.txt
runuser -u wn7 -- ln -s /var/www/wn8/public/secret.txt /var/www/wn7/public/leak.txt
# (403 by itself; 404 where the site's "no such file" fallback answers first.)
leak=$(site example.org /leak.txt; cat /tmp/out)
case "$leak" in *secret8*) fail "a link handed out another account's file: $leak" ;; 40[34]*) echo "ok: a link to another account's file is not served" ;; *) fail "link to another account's file: got '$leak'" ;; esac
runuser -u wn7 -- sh -c 'echo mine > /var/www/wn7/public/own.txt; ln -s own.txt /var/www/wn7/public/link.txt'
expect "a link to the account's own file is" "$(site example.org /link.txt; cat /tmp/out)" "200mine"
# The same with the site's folder itself swapped for a link to the other account's folder.
mv /var/www/wn7/public /var/www/wn7/public.real; runuser -u wn7 -- ln -s /var/www/wn8/public /var/www/wn7/public
swap=$(site example.org /secret.txt; cat /tmp/out)
rm /var/www/wn7/public; mv /var/www/wn7/public.real /var/www/wn7/public
case "$swap" in *secret8*) fail "the site's folder as a link handed out another account's file: $swap" ;; 40[34]*) echo "ok: the site's folder as a link to another account's is not served" ;; *) fail "site folder as a link: got '$swap'" ;; esac
rm /var/www/wn7/public/leak.txt /var/www/wn7/public/link.txt /var/www/wn7/public/own.txt /var/www/wn8/public/secret.txt
expect "domain is unique" "$(call create 9 example.org)" "already in use"
expect "bad domain is refused" "$(call create 9 'x;y')" "400"

# The client's own actions: additional domains.
CA=add-domain; CI=shop.example.com
expect "add a domain" "$(call custom 7 example.org)" '"Additional domains":"shop.example.com"'
expect "added domain is served" "$(site shop.example.com /who.php; cat /tmp/out)" "php-as-wn7"
expect "a taken domain is refused" "$(call custom 8 other.org)" "already in use"
CI=nodns.example.com
expect "a domain that points elsewhere is refused" "$(call custom 7 example.org)" "together with this account's other domains (shop.example.com)"
expect "and is not served" "$(plain nodns.example.com /; cat /tmp/out)" "nginx"

runuser -u wn7 -- setsid sleep 600 >/dev/null 2>&1 &
# And a program that keeps starting its successor: each one lives for a moment only.
printf '#!/bin/sh\nsetsid sh "$0" >/dev/null 2>&1 &\nsleep 0.01\n' > /var/www/wn7/chain.sh; chown wn7: /var/www/wn7/chain.sh
runuser -u wn7 -- setsid sh /var/www/wn7/chain.sh >/dev/null 2>&1 &
# And one that stops everything of the account over and over, the agent's helper included.
printf '#!/bin/sh\nwhile :; do kill -s STOP -1 2>/dev/null; done\n' > /var/www/wn7/stop.sh; chown wn7: /var/www/wn7/stop.sh
for n in $(seq 40); do runuser -u wn7 -- setsid sh /var/www/wn7/stop.sh >/dev/null 2>&1 & done
# And both in one: each one stops all it can, starts its successor and ends. A helper the account
# may signal never gets to its kill here.
printf '#!/bin/sh\nkill -s STOP -1 2>/dev/null\nsetsid sh "$0" >/dev/null 2>&1 &\n' > /var/www/wn7/both.sh; chown wn7: /var/www/wn7/both.sh
runuser -u wn7 -- setsid sh /var/www/wn7/both.sh >/dev/null 2>&1 &
# A database session that is open when the suspension comes must not go on working.
mariadb -u wn7 -p"$DBPW" wn7 -e 'SELECT SLEEP(300)' >/dev/null 2>&1 &
sleep 1
[ "$(mariadb -N -e "SELECT count(*) FROM information_schema.processlist WHERE user = 'wn7'")" = 1 ] || fail "the test's own database session did not start"
pgrep -u wn7 sleep >/dev/null || fail "the test's own process did not start"
began=$(date +%s)
expect "suspend" "$(call suspend 7 example.org)" "200"
[ $(( $(date +%s) - began )) -lt 60 ] || fail "the account held its own suspension up"
[ "$(mariadb -N -e "SELECT count(*) FROM information_schema.processlist WHERE user = 'wn7'")" = 0 ] || fail "a database session of the suspended account is still open"
echo "ok: suspension ends the account's open database sessions"
expect "suspended site answers 503" "$(site example.org /)" "503"
sleep 1
pgrep -u wn7 >/dev/null && fail "a suspended account still has processes running: $(pgrep -u wn7 -a | head -3)"
echo "ok: suspension ends what the account left running"
# An action of the client that arrives after the suspension must not bring the site back.
CA=add-domain; CI=late.example.com
expect "a suspended account takes no client actions" "$(call custom 7 example.org)" "suspended"
CA=set-cron; CI='* * * * * true'
expect "nor a scheduled task" "$(call custom 7 example.org)" "suspended"
expect "and stays suspended" "$(site example.org /)" "503"
expect "suspended database is locked" "$(db wn7 "$DBPW" wn7)" "db-denied"
expect "other account unaffected" "$(site other.org /)" "200"
expect "unsuspend" "$(call unsuspend 7 example.org)" "200"
expect "site is back" "$(site example.org /who.php; cat /tmp/out)" "php-as-wn7"
expect "database is back" "$(db wn7 "$DBPW" wn7)" "db-ok"
expect "added domain survived the suspension" "$(site shop.example.com /who.php; cat /tmp/out)" "php-as-wn7"
# A suspension billing never heard of (it failed half-way, or its answer came too late): the
# renewal of the paid term switches everything on again.
expect "suspend, unknown to billing" "$(call suspend 7 example.org)" "200"
expect "renew" "$(call renew 7 example.org)" "200"
expect "a renewal brings the site back" "$(site example.org /who.php; cat /tmp/out)" "php-as-wn7"
expect "a renewal brings the database back" "$(db wn7 "$DBPW" wn7)" "db-ok"
CA=new-database-password; CI=
NEWPW=$(call custom 7 example.org | sed -n 's/.*"Database password":"\([^"]*\)".*/\1/p')
[ -n "$NEWPW" ] && [ "$NEWPW" != "$DBPW" ] || fail "no new database password"
expect "new database password works" "$(db wn7 "$NEWPW" wn7)" "db-ok"
# One account cannot take every connection the database server has.
HOLD=""
for i in $(seq 25); do mariadb -u wn7 -p"$NEWPW" wn7 -e 'SELECT SLEEP(4)' >/dev/null 2>&1 & HOLD="$HOLD $!"; done
sleep 1
expect "the 26th connection of one account is refused" "$(db wn7 "$NEWPW" wn7)" "db-denied"
wait $HOLD
expect "and it works again once they are closed" "$(db wn7 "$NEWPW" wn7)" "db-ok"
expect "old database password is dead" "$(db wn7 "$DBPW" wn7)" "db-denied"
# A scheduled task; real cron gets until the end of this script to run it.
CA=set-cron; CI='* * * * * touch public/cron-ran'
expect "set a scheduled task" "$(call custom 7 example.org)" '"Scheduled task":"* * * * * touch public/cron-ran"'
CI='* * * * * root id'
call custom 8 other.org >/dev/null
expect "the task file is for root's eyes only" "$(stat -c '%U %a' /etc/cron.d/webnoobs-wn8)" "root 600"
grep -q ' wn8 cd /var/www/wn8 && root id' /etc/cron.d/webnoobs-wn8 || fail "a task must run as its account, whatever it says"
# An account that had the file open while others could read it learns nothing from it later.
chmod 644 /etc/cron.d/webnoobs-wn8
runuser -u wn8 -- sh -c 'exec 3</etc/cron.d/webnoobs-wn8; sleep 3; cat <&3 >/tmp/cron-peek' &
PEEK=$!
sleep 1
CI='* * * * * curl -H token-S3CRET https://example.org/'
call custom 8 other.org >/dev/null
wait $PEEK
grep -q S3CRET /etc/cron.d/webnoobs-wn8 || fail "the new task was not stored"
grep -q S3CRET /tmp/cron-peek && fail "an account read a task's command through a file it had opened before"
echo "ok: a task file opened earlier shows nothing new"
CI='@reboot touch /tmp/x'
expect "a task that is no schedule is refused" "$(call custom 7 example.org)" "five time fields"

# An SSH key: real sshd lets its owner transfer files, and nobody else, and nothing but files.
ssh-keygen -q -t ed25519 -N '' -C kim@laptop -f /tmp/key
ssh-keygen -q -t ed25519 -N '' -f /tmp/otherkey
sftp_as() { echo ls | sftp -q -i "$1" -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -b - wn7@127.0.0.1 2>&1 || echo sftp-refused; }
expect "no key, no SFTP" "$(sftp_as /tmp/key)" "sftp-refused"
CA=set-ssh-key; CI=$(cat /tmp/key.pub)
expect "set an SSH key" "$(call custom 7 example.org)" '"SSH key":"ssh-ed25519 '
expect "SFTP with the key" "$(sftp_as /tmp/key)" "public"
expect "another key is refused" "$(sftp_as /tmp/otherkey)" "sftp-refused"
case "$(ssh -i /tmp/key -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null wn7@127.0.0.1 id 2>&1 || true)" in *uid=*) fail "the key runs commands" ;; *) echo "ok: the key runs no commands" ;; esac
# The account can put a key file of its own there by SFTP, without our "restrict". Even then
# its login is no tunnel into the server or out to the Internet: sshd refuses forwarding.
printf 'put /tmp/otherkey.pub .ssh/authorized_keys\n' | sftp -q -i /tmp/key -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -b - wn7@127.0.0.1 >/dev/null 2>&1
ssh -i /tmp/otherkey -N -L 127.0.0.1:8022:127.0.0.1:80 -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null wn7@127.0.0.1 2>/dev/null &
tunnel=$!; sleep 2
expect "no tunnel through an account" "$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://127.0.0.1:8022/ || true)" "000"
kill $tunnel 2>/dev/null || true
CA=set-ssh-key; CI=$(cat /tmp/key.pub)
expect "set the SSH key again" "$(call custom 7 example.org)" '"SSH key":"ssh-ed25519 '
[ "$(stat -c '%U %a' /var/www/wn7/.ssh/authorized_keys)" = "wn7 600" ] || fail "the key file belongs to the account alone"
CI="no-pty $(cat /tmp/otherkey.pub)"
expect "a line with options is refused" "$(call custom 7 example.org)" "not a public SSH key"
expect "suspend with a key" "$(call suspend 7 example.org)" "200"
expect "a suspended account's key is refused" "$(sftp_as /tmp/key)" "sftp-refused"
expect "unsuspend with a key" "$(call unsuspend 7 example.org)" "200"
expect "SFTP is back" "$(sftp_as /tmp/key)" "public"
CA=remove-ssh-key; CI=
expect "remove the SSH key" "$(call custom 7 example.org)" "200"
expect "SFTP without the key" "$(sftp_as /tmp/key)" "sftp-refused"

# Backup and restore: files and database come back, made and unpacked with the account's own rights.
echo v1 > /var/www/wn7/public/marker.txt; chown wn7:wn7 /var/www/wn7/public/marker.txt
mariadb wn7 -e "CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('v1')"
# An additional database: the account's user reaches it and no other account's, and backups hold it.
CA=add-database; CI=shop
expect "add a database" "$(call custom 7 example.org)" '"More databases":"wn7_shop"'
expect "the account's user reaches it" "$(db wn7 "$NEWPW" wn7_shop)" "db-ok"
expect "but not another account's database" "$(db wn7 "$NEWPW" wn8)" "db-denied"
CI='x`; DROP DATABASE wn8; --'
expect "a name that is no name is refused" "$(call custom 7 example.org)" "lowercase letters and digits"
mariadb -u wn7 -p"$NEWPW" wn7_shop -e "CREATE TABLE t (v TEXT); INSERT INTO t VALUES ('shop1')"
CA=backup; CI=; DATA='{"More databases":"wn7_shop"}'
BACKUP=$(field "$(call custom 7 example.org)" "Backups")
DATA=
tar -tzf "/var/www/wn7/backups/$BACKUP" | grep -q '^./database-shop.sql$' || fail "the additional database is not in the backup"
[ -e /var/www/wn7/database-shop.sql ] && fail "the additional dump was left lying in the home directory"
case "$BACKUP" in site-*.tar.gz) echo "ok: backup $BACKUP" ;; *) fail "no backup: '$BACKUP'" ;; esac
expect "backup belongs to the account and is private" "$(stat -c '%U %a' "/var/www/wn7/backups/$BACKUP")" "wn7 600"
expect "backup holds the site and the database" "$(tar -tzf "/var/www/wn7/backups/$BACKUP" | tr '\n' ' ')" "./public/marker.txt"
tar -tzf "/var/www/wn7/backups/$BACKUP" | grep -q '^./database.sql$' || fail "no database dump in the backup"
[ -e /var/www/wn7/database.sql ] && fail "the dump was left lying in the home directory"
# A file the client keeps under the dump's name is not replaced: the backup asks them to move it.
runuser -u wn7 -- sh -c 'echo mine > /var/www/wn7/database.sql'
CA=backup; CI=
expect "a backup does not replace the client's own database.sql" "$(call custom 7 example.org)" "rename or move"
expect "and the file is as it was" "$(cat /var/www/wn7/database.sql)" "mine"
rm -f /var/www/wn7/database.sql
# The account's user writes the dump; that process must not carry the agent's environment (the
# database admin command is in it). A pipe at the dump's name makes the writer wait to be looked at.
runuser -u wn7 -- mkfifo /var/www/wn7/database.sql
CA=backup; CI=
call custom 7 example.org > /dev/null &
WRITER=$!
sleep 3
# Looked at as the account itself: root in a container may not read another user's environment.
leaked=$(env -i PATH="$PATH" runuser -u wn7 -- sh -c 'for pid in $(pgrep -u wn7); do tr "\\0" "\\n" < "/proc/$pid/environ" 2>/dev/null; done' | grep -E '^(MYSQL|MYSQLDUMP|AGENT_[A-Z_]+)=' | sort -u | cut -d= -f1 | tr '\n' ' ')
cat /var/www/wn7/database.sql > /dev/null; wait "$WRITER"
rm -f "/var/www/wn7/backups/$(ls -1 /var/www/wn7/backups | sort | tail -n 1)"
[ -z "$leaked" ] && echo "ok: the dump's writer does not carry the agent's environment" || fail "a process of the account carries the agent's settings: $leaked"
# A backup that fails after the dump was written (here: the archive cannot be written) leaves no
# dump behind; it would stay in the account and refuse every later backup.
chmod 500 /var/www/wn7/backups
CA=backup; CI=
case "$(call custom 7 example.org)" in *200) fail "a backup that could not be written reported success" ;; esac
[ -e /var/www/wn7/database.sql ] && fail "a failed backup left its dump in the home directory"
chmod 700 /var/www/wn7/backups
sleep 1 # a backup's name is its second; the one made above must keep its own
expect "the next backup works" "$(call custom 7 example.org)" '"Backups":'
rm -f "/var/www/wn7/backups/$(ls -1 /var/www/wn7/backups | sort | tail -n 1)"
echo "ok: a failed backup leaves no dump behind"
CA=usage
call custom 7 example.org | grep -Eq '"Disk usage":"[0-9]+ MB"' && echo "ok: disk usage is measured" || fail "disk usage was not measured"
[ -e /run/webnoobs-usage-wn7 ] && fail "the measurement was left lying in /run"
echo v2 > /var/www/wn7/public/marker.txt; mariadb wn7 -e "UPDATE t SET v = 'v2'"; mariadb wn7_shop -e "UPDATE t SET v = 'shop2'"
CA=restore-backup; CI="site-19990101-000000.tar.gz"
expect "unknown backup is refused" "$(call custom 7 example.org)" "There is no backup named"
CI='site-20260101-000000.tar.gz; id'
expect "a name that is no backup name is refused" "$(DATA='{}' call custom 7 example.org)" "There is no backup named"
CI=$BACKUP; DATA='{"Database password":"not-the-password"}'
case "$(call custom 7 example.org)" in *200) fail "a restore whose database import was refused reported success" ;; *) echo "ok: a refused database import fails the restore" ;; esac
# A restore whose import fails must not leave the unpacked dump: it would refuse every later one.
mkdir /tmp/bad && echo 'THIS IS NOT SQL;' > /tmp/bad/database.sql && tar -czf /var/www/wn7/backups/site-20000101-000000.tar.gz -C /tmp/bad database.sql && chown wn7: /var/www/wn7/backups/site-20000101-000000.tar.gz
CI=site-20000101-000000.tar.gz; DATA="{\"Database password\":\"$NEWPW\"}"
case "$(call custom 7 example.org)" in *200) fail "a dump that is no SQL was restored";; esac
[ -e /var/www/wn7/database.sql ] && fail "a failed restore left its dump in the home directory"
rm -f /var/www/wn7/backups/site-20000101-000000.tar.gz
echo "ok: a failed restore leaves no dump behind"
# A dump may carry shell lines for the database client; what such a line leaves running ends with the restore.
mkdir /tmp/stay && printf '%s\n' '\! sleep 777 &' 'SELECT 1;' > /tmp/stay/database.sql && tar -czf /var/www/wn7/backups/site-20000102-000000.tar.gz -C /tmp/stay database.sql && chown wn7: /var/www/wn7/backups/site-20000102-000000.tar.gz
CI=site-20000102-000000.tar.gz; call custom 7 example.org >/dev/null
pgrep -f 'sleep 777' >/dev/null && fail "a program started by a restored dump outlived the restore"
# One that leaves the group (setsid) is the account's own program like any other, but it must not
# keep anything of the agent's: each such restore would cost the agent one open file for good.
AGENT_PID=$(pgrep -x webnoobs-agent | head -n 1); FDS=$(ls /proc/$AGENT_PID/fd | wc -l)
printf '%s\n' '\! setsid sleep 778 &' 'SELECT 1;' > /tmp/stay/database.sql && tar -czf /var/www/wn7/backups/site-20000102-000000.tar.gz -C /tmp/stay database.sql && chown wn7: /var/www/wn7/backups/site-20000102-000000.tar.gz
for n in 1 2 3; do call custom 7 example.org >/dev/null; done
sleep 3
[ "$(ls /proc/$AGENT_PID/fd | wc -l)" -le "$FDS" ] || fail "restores left open files in the agent: $FDS before, $(ls /proc/$AGENT_PID/fd | wc -l) after"
pkill -f 'sleep 778' || true
echo "ok: a program that leaves the group keeps nothing of the agent's open"
rm -f /var/www/wn7/backups/site-20000102-000000.tar.gz
echo "ok: nothing a restored dump starts outlives the restore"
CI=$BACKUP; DATA="{\"Database password\":\"$NEWPW\",\"More databases\":\"wn7_shop\"}"
expect "restore" "$(call custom 7 example.org)" "200"
DATA=
expect "files are restored" "$(cat /var/www/wn7/public/marker.txt)" "v1"
expect "database is restored" "$(mariadb -N wn7 -e 'SELECT v FROM t')" "v1"
expect "the additional database is restored" "$(mariadb -N wn7_shop -e 'SELECT v FROM t')" "shop1"
[ -e /var/www/wn7/database-shop.sql ] && fail "the additional dump was left lying after the restore"
# Two of the account's databases linked by a foreign key: removing the one pointed at still works.
mariadb -u wn7 -p"$NEWPW" -e "CREATE TABLE wn7_shop.p (id INT PRIMARY KEY) ENGINE=InnoDB; CREATE TABLE wn7.c (pid INT, FOREIGN KEY (pid) REFERENCES wn7_shop.p(id)) ENGINE=InnoDB"
CA=remove-database; CI=shop; DATA='{"More databases":"wn7_shop"}'
expect "remove the database" "$(call custom 7 example.org)" "200"
expect "a removal whose answer got lost can be repeated" "$(call custom 7 example.org)" "200"
expect "the right to it is gone as well" "$(mariadb -N -e "SHOW GRANTS FOR 'wn7'@'localhost'" | grep -c shop)" "0"
DATA=
expect "it is gone" "$(mariadb -N -e "SHOW DATABASES LIKE 'wn7\\_shop'" | wc -l)" "0"
# The backup still holds that database's dump: restoring it brings back the rest and skips the dump.
mariadb wn7 -e "UPDATE t SET v = 'v3'"
CA=restore-backup; CI=$BACKUP; DATA="{\"Database password\":\"$NEWPW\"}"
# (The status is the last thing in the answer; an error text may hold "200" anywhere.)
case "$(call custom 7 example.org)" in *200) echo "ok: restore after a database was removed" ;; *) fail "a restore stopped at the dump of a database that was removed" ;; esac
DATA=
expect "the main database is restored" "$(mariadb -N wn7 -e 'SELECT v FROM t')" "v1"
expect "the removed database stays removed" "$(mariadb -N -e "SHOW DATABASES LIKE 'wn7\\_shop'" | wc -l)" "0"
[ -e /var/www/wn7/database-shop.sql ] && fail "the skipped dump was left lying in the home directory"
expect "restored files belong to the account" "$(stat -c '%U' /var/www/wn7/public/marker.txt)" "wn7"
# A program running as the account must not know the agent's secret: with it the client could
# command the agent for every account. The pipe makes the backup's writer wait, so it can be looked at.
runuser -u wn7 -- mkfifo /var/www/wn7/database.sql
CA=backup; CI=
call custom 7 example.org > /dev/null &
waiting=$!
sleep 3
# Looked at as the account itself (root in a container may not read it), without the secret in the looker's own environment.
holders=$(env -u AGENT_SECRET runuser -u wn7 -- sh -c 'for pid in $(pgrep -u wn7); do grep -aqF "$0" "/proc/$pid/environ" && ps -o args= -p "$pid"; done; true' "$AGENT_SECRET")
cat /var/www/wn7/database.sql > /dev/null; wait "$waiting"
rm -f "/var/www/wn7/backups/$(ls -1 /var/www/wn7/backups | sort | tail -n 1)"
[ -z "$holders" ] && echo "ok: the account's programs do not get the agent's secret" || fail "a program of the account holds the agent's secret: $holders"

# Mailboxes: Postfix takes the mail in, Dovecot stores it in the account's home and serves it.
printf 'Subject: hello\n\nfirst mail\n' > /tmp/mail.txt
# smtp <port> <from> <to> [curl options] -> "exit 0" if the server took the mail
smtp() { port=$1; from=$2; to=$3; shift 3; curl -sk --max-time 30 "$@" "smtp://127.0.0.1:$port" --mail-from "$from" --mail-rcpt "$to" -T /tmp/mail.txt >/dev/null 2>&1 && echo "exit 0" || echo "exit $?"; }
imap() { curl -sk --max-time 30 --user "$1:$2" "imaps://127.0.0.1/INBOX;MAILINDEX=${3:-1}" 2>&1 && echo "exit 0" || echo "exit $?"; }
# arrived <mailbox directory> <count> -> the number of mails in it, after waiting for <count> (read mail moves from new/ to cur/)
count() { ls "$1/Maildir/new" "$1/Maildir/cur" 2>/dev/null | grep -c '^[0-9]' || true; }
arrived() { i=0; while [ "$(count "$1")" -lt "$2" ] && [ $i -lt 20 ]; do sleep 1; i=$((i+1)); done; count "$1"; }
CA=add-mailbox; CI=Info@Example.org
# Anyone can order with any domain; mail for it needs the owner's word in the domain's DNS.
expect "no mailbox before the domain is proven" "$(call custom 7 example.org)" "TXT record _webnoobs.example.org to webnoobs-verify=wn7"
proof 8 example.org
expect "nor with a record that names another account" "$(call custom 7 example.org)" "TXT record _webnoobs.example.org"
grep -qs "example.org" /etc/webnoobs-mail/domains && fail "an unproven domain reached the mail tables"
proof 7 example.org; proof 8 other.org; proof 7 shop.example.com
added=$(call custom 7 example.org)
MPW=$(field "$added" "info@example.org")
expect "add a mailbox" "$added" '"Mail server (user name: the address)":"localhost, IMAP 993, SMTP 587"'
expect "a mailbox at someone else's domain is refused" "$(CI=info@other.org call custom 7 example.org)" "not a mailbox address of this account"
CI=post@other.org
OPW=$(field "$(call custom 8 other.org)" "post@other.org")
expect "mail from outside is taken" "$(smtp 25 someone@elsewhere.test info@example.org)" "exit 0"
BOX=/var/www/wn7/mail/example.org/info
expect "and arrives" "$(arrived $BOX 1)" "1"
expect "in the account's home, as its user" "$(stat -c %U $BOX/Maildir/new/* | head -n 1)" "wn7"
expect "the owner reads it over IMAP" "$(imap info@example.org "$MPW")" "first mail"
# Sending comes before the failed logins below: Dovecot slows down an address that guesses passwords.
expect "the owner sends on port 587" "$(smtp 587 info@example.org post@other.org --ssl-reqd --user "info@example.org:$MPW")" "exit 0"
expect "which arrives at the other account" "$(arrived /var/www/wn8/mail/other.org/post 1)" "1"
expect "but not under someone else's address" "$(smtp 587 post@other.org info@example.org --ssl-reqd --user "info@example.org:$MPW")" "exit 55"
expect "and nobody sends without logging in" "$(smtp 587 info@example.org post@other.org --ssl-reqd)" "exit 55"
expect "a wrong password is refused" "$(imap info@example.org wrong)" "exit 67"
expect "the other account's password does not open it" "$(imap info@example.org "$OPW")" "exit 67"
expect "a system user is no mailbox" "$(imap wn7 "$(field "$created" "Password")")" "exit 67"
expect "an address that does not exist is refused at the door" "$(smtp 25 someone@elsewhere.test nobody@example.org)" "exit 55"
expect "password hashes are out of the accounts' reach" "$(runuser -u wn8 -- cat /etc/webnoobs-mail/private/passwd 2>&1)" "Permission denied"
# Nor may an account read who else has which address and where their mail is forwarded to.
for table in users mailboxes forwards domains mailboxes.db forwards.db; do
    runuser -u wn8 -- cat "/etc/webnoobs-mail/$table" >/dev/null 2>&1 && fail "an account can read the mail table $table"
done
echo "ok: the mail tables are out of the accounts' reach"
# A connection to port 587 that is open while the account is suspended: a login made on it would go on sending.
sleep 120 | openssl s_client -starttls smtp -connect 127.0.0.1:587 -quiet >/dev/null 2>&1 &
sleep 2
pgrep -f "openssl s_client -starttls smtp" >/dev/null || fail "no open connection to port 587 to test with"
expect "suspend with a mailbox" "$(call suspend 7 example.org)" "200"
sleep 1
pgrep -f "openssl s_client -starttls smtp" >/dev/null && fail "a connection to port 587 outlived the suspension"
echo "ok: the suspension ends open connections for sending"
expect "a suspended account cannot log in" "$(imap info@example.org "$MPW")" "exit 67"
expect "but its mail is still taken" "$(smtp 25 someone@elsewhere.test info@example.org; arrived $BOX 2)" "2"
expect "unsuspend with a mailbox" "$(call unsuspend 7 example.org)" "200"
expect "the owner is back in" "$(imap info@example.org "$MPW" 2)" "first mail"
(printf 'a login info@example.org %s\r\n' "$MPW"; sleep 120) | openssl s_client -quiet -connect 127.0.0.1:993 >/dev/null 2>&1 &
sleep 2
doveadm who 2>/dev/null | grep -q info@example.org || fail "no open IMAP session to test with"
CA=new-mailbox-password; CI=info@example.org
NEWMPW=$(field "$(call custom 7 example.org)" "info@example.org")
sleep 1
doveadm who 2>/dev/null | grep -q info@example.org && fail "an IMAP session outlived the new mailbox password"
echo "ok: the new mailbox password ends open IMAP sessions"
expect "the new mailbox password works" "$(imap info@example.org "$NEWMPW")" "first mail"
expect "the old one is dead" "$(imap info@example.org "$MPW")" "exit 67"
CA=add-mailbox; CI=hi@shop.example.com
expect "a mailbox at an additional domain" "$(call custom 7 example.org)" '"hi@shop.example.com"'
CA=remove-domain; CI=shop.example.com
expect "a domain with mailboxes stays" "$(call custom 7 example.org)" "still has mail addresses"
CA=add-forward; CI='sales@example.org post@other.org'
expect "add a forwarding address" "$(call custom 7 example.org)" '"sales@example.org":"→ post@other.org"'
expect "mail to it is taken" "$(smtp 25 someone@elsewhere.test sales@example.org)" "exit 0"
expect "and arrives where it points" "$(arrived /var/www/wn8/mail/other.org/post 2)" "2"
CA=remove-mailbox; CI=sales@example.org
expect "remove the forwarding address" "$(call custom 7 example.org)" "200"
expect "then its mail is refused" "$(smtp 25 someone@elsewhere.test sales@example.org)" "exit 55"
runuser -u wn7 -- sh -c 'echo "|/usr/bin/touch /var/www/wn7/ran-by-mail" > /var/www/wn7/.forward'
sendmail wn7 < /tmp/mail.txt; sleep 3
[ -e /var/www/wn7/ran-by-mail ] && fail "mail to the system user started a program from the account's .forward"
echo "ok: a .forward in the account's home starts no program"
rm -f /var/www/wn7/.forward
CA=add-forward; CI='*@example.org post@other.org'
expect "add a catch-all" "$(call custom 7 example.org)" '@example.org":"→ post@other.org"'
expect "any address of the domain is taken now" "$(smtp 25 someone@elsewhere.test whoever@example.org)" "exit 0"
expect "and goes where the catch-all points" "$(arrived /var/www/wn8/mail/other.org/post 3)" "3"
before=$(count $BOX)
expect "a mailbox still takes its own mail" "$(smtp 25 someone@elsewhere.test info@example.org)" "exit 0"
expect "into its own folder" "$(arrived $BOX $((before + 1)))" "$((before + 1))"
expect "not into the catch-all's" "$(count /var/www/wn8/mail/other.org/post)" "3"
CA=remove-mailbox; CI='*@example.org'
expect "remove the catch-all" "$(call custom 7 example.org)" "200"
expect "then unknown addresses are refused again" "$(smtp 25 someone@elsewhere.test whoever@example.org)" "exit 55"
CA=remove-mailbox; CI=hi@shop.example.com
expect "remove a mailbox" "$(call custom 7 example.org)" "200"
# Asked again: gone is gone, unless billing still lists the address (a removal that failed
# half-way, the mail still on disk): then it is finished.
expect "removing it again is refused" "$(call custom 7 example.org)" "400"
runuser -u wn7 -- mkdir -p /var/www/wn7/mail/shop.example.com/hi
DATA='{"hi@shop.example.com":"x"}'
expect "a half-done removal is finished" "$(call custom 7 example.org)" "200"
DATA=
[ ! -e /var/www/wn7/mail/shop.example.com/hi ] || fail "the mail of a removed mailbox is still there"
# A plan with room for one more address than the account has: the one after it is refused.
ROOM=$(( $(grep -vc '^#' /etc/webnoobs-mail/private/wn7) + 1 ))
CA=add-mailbox; CI=eins@example.org; CONFIG="{\"mail_addresses\":$ROOM}"
expect "the plan's last free address" "$(call custom 7 example.org)" "200"
CI=zwei@example.org
expect "the plan's limit holds" "$(call custom 7 example.org)" "at most $ROOM addresses"
CA=add-forward; CI='zwei@example.org kim@elsewhere.test'
expect "for forwarding addresses too" "$(call custom 7 example.org)" "at most $ROOM addresses"
CA=remove-mailbox; CI=eins@example.org; CONFIG=
expect "tidy up" "$(call custom 7 example.org)" "200"
CA=add-mailbox; CI=last@example.org
expect "one more mailbox, to be terminated with the account" "$(call custom 7 example.org)" '"last@example.org"'
CA=remove-mailbox; CI=info@example.org
expect "remove the first mailbox" "$(call custom 7 example.org)" "200"
[ -e $BOX ] && fail "the removed mailbox's mail is still there"
expect "a removed mailbox takes no mail" "$(smtp 25 someone@elsewhere.test info@example.org)" "exit 55"
expect "its neighbour still does" "$(smtp 25 someone@elsewhere.test last@example.org)" "exit 0"

CA=remove-domain; CI=shop.example.com
expect "remove a domain" "$(call custom 7 example.org)" "200"
i=0; while [ ! -e /var/www/wn7/public/cron-ran ] && [ $i -lt 75 ]; do sleep 1; i=$((i+1)); done
expect "cron ran the task as the account" "$(stat -c %U /var/www/wn7/public/cron-ran 2>&1)" "wn7"
expect "removed domain is gone" "$(plain shop.example.com /; cat /tmp/out)" "nginx"

# An account cannot hold the agent up: a named pipe where the backup writes its dump would make
# that step wait for ever; it is stopped after AGENT_STEP_SECONDS and the next action works.
runuser -u wn7 -- mkfifo /var/www/wn7/database.sql
CA=backup; CI=
expect "a backup that hangs is stopped" "$(call custom 7 example.org)" "took longer than 15 seconds"
pgrep -u wn7 -x cat >/dev/null && fail "the stopped step left its process behind"
[ -e /var/lib/webnoobs-agent/dumps/wn7 ] && fail "the stopped backup left the database dump behind"
rm -f /var/www/wn7/database.sql
expect "the agent works again after that" "$(call custom 7 example.org)" '"Backups":'
# A program of the account that keeps starting its successor must not outlive the account or block its end.
uid7=$(id -u wn7)
cat > /var/www/wn7/chain.sh <<'CHAIN'
#!/bin/sh
# One successor, then exit: the number of processes stays the same, their ids keep changing.
setsid sh "$0" &
CHAIN
chown wn7 /var/www/wn7/chain.sh
for n in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do runuser -u wn7 -- setsid sh /var/www/wn7/chain.sh >/dev/null 2>&1; done
sleep 1
echo '* * * * * true' > /var/spool/cron/crontabs/wn7
[ "$(id -u wn7)" = 2000007 ] || fail "the account has not the user id of its service number: $(id -u wn7)"
[ "$(id -g wn7)" = 2000007 ] || fail "the account has not the group id of its service number: $(id -g wn7)"
# A database of the account that billing never heard of (the answer to "add database" was lost).
mariadb -e 'CREATE DATABASE wn7_lost; CREATE DATABASE wn70_other'
expect "terminate" "$(call terminate 7 '')" "200"
expect "terminate takes the account's unlisted database along, and no other" "$(mariadb -N -e "SHOW DATABASES LIKE 'wn7%'" | tr '\n' ' ')" "wn70_other "
mariadb -e 'DROP DATABASE wn70_other'
getent group wn7 >/dev/null && fail "the group of the terminated account is still there"
[ -e /var/spool/cron/crontabs/wn7 ] && fail "the crontab of the terminated account is still there"
echo "ok: terminate takes the account's group and crontab along"
sleep 1
[ -n "$(ps -eo uid= | grep -w "$uid7")" ] && fail "programs of the terminated account are still running: $(ps -eo uid=,args= | grep -w "^ *$uid7" | head -3)"
id wn7 2>/dev/null && fail "user wn7 still exists"
[ -e /var/www/wn7 ] && fail "home of wn7 still exists"
expect "terminated site is gone" "$(plain example.org /; cat /tmp/out)" "nginx"
[ -e /etc/letsencrypt/live/example.org ] && fail "certificate of example.org still exists"
mariadb -e 'SHOW DATABASES; SELECT user FROM mysql.user' | grep -q wn7 && fail "database or database user wn7 still exists"
[ -e /etc/cron.d/webnoobs-wn7 ] && fail "the scheduled task of a terminated account is still there"
grep -q wn7 /etc/webnoobs-mail/users && fail "a mailbox of the terminated account is still there"
# (From this machine Postfix would relay mail for a domain it no longer knows, so ask its tables.)
postmap -q last@example.org hash:/etc/webnoobs-mail/mailboxes >/dev/null && fail "Postfix still knows a mailbox of the terminated account"
postmap -q example.org hash:/etc/webnoobs-mail/domains >/dev/null && fail "Postfix still takes mail for the terminated account's domain"
expect "the other account's mailbox still works" "$(imap post@other.org "$OPW")" "first mail"
expect "terminate again is harmless" "$(call terminate 7 '')" "200"
# What an interrupted terminate left of the home directory goes on its repeat.
mkdir -p /var/www/wn7/public && echo left > /var/www/wn7/public/index.html
expect "terminate once more" "$(call terminate 7 '')" "200"
[ -e /var/www/wn7 ] && fail "a terminated account's home directory is still there"
echo "ok: a repeated terminate removes what was left of the home directory"
# A click that arrives after the account is gone must not write a PHP pool for the missing user:
# PHP-FPM would stop for every site at its next reload.
CA=add-domain; CI=late.example.com
late=$(call custom 7 example.org)
ls "$PHP_POOL_DIR" | grep -q wn7 && fail "a PHP pool was written for the deleted account: $late"
expect "a late click on the deleted account is refused" "$late" "does not exist"
expect "other account still up" "$(site other.org /)" "200"

# An agent started after an update brings the sites an older one wrote up to date.
CONF=$(grep -rl "server_name other.org" /etc/nginx | head -1)
sed -i '/client_max_body_size/d' "$CONF"
pkill -x webnoobs-agent; sleep 1
/src/target/release/webnoobs-agent &
sleep 2
grep -q "client_max_body_size" "$CONF" && echo "ok: a restarted agent rewrites an older site" || fail "the restarted agent left the old configuration in $CONF"
expect "and the site is still served" "$(site other.org /)" "200"

if [ -n "${QUOTA_FILESYSTEM:-}" ]; then
    # Disk quota: the plan's limit holds, and a plan change moves it.
    fill() { runuser -u wn9 -- dd if=/dev/zero of=/var/www/wn9/public/big bs=1M count=10 2>/dev/null || true; stat -c %s /var/www/wn9/public/big; }
    CA=; CI=; CONFIG='{"disk_mb":5}'
    expect "create with a disk limit" "$(call create 9 quota.example)" '"Disk space":"5 MB"'
    [ "$(fill)" -lt 6000000 ] && echo "ok: 10 MB do not fit into 5 MB" || fail "the quota did not stop a 10 MB file"
    CONFIG='{"disk_mb":50}'
    expect "plan change raises the limit" "$(call change 9 quota.example)" '"Disk space":"50 MB"'
    [ "$(fill)" -eq 10485760 ] && echo "ok: 10 MB fit into 50 MB" || fail "10 MB did not fit after the plan change"
    CONFIG=
    expect "terminate the quota account" "$(call terminate 9 '')" "200"
else
    echo "skipped: disk quotas (run the container with --privileged to test them)"
fi
echo "ALL OK"
