#!/bin/sh
# Prepares Postfix and Dovecot (Debian 12 or 13 packages postfix, dovecot-imapd, dovecot-lmtpd) for the
# mailboxes webnoobs-agent manages. Run once as root, then restart both and start the agent with
#   MAIL_DIR=/etc/webnoobs-mail
#   MAIL_UPDATE="postmap /etc/webnoobs-mail/mailboxes /etc/webnoobs-mail/domains /etc/webnoobs-mail/forwards"
set -eu
# Whatever root's shell has set: Postfix and Dovecot must be able to read what is made here.
umask 022
D=/etc/webnoobs-mail

# The password hashes: for root and Dovecot's login check, nobody else.
mkdir -p "$D/private"
chgrp dovecot "$D/private"
chmod 750 "$D/private"
for f in private/passwd users mailboxes domains forwards; do [ -e "$D/$f" ] || : > "$D/$f"; done
# Who has which address and where mail is forwarded to is nobody's business on a server full of
# hosting accounts: Postfix reads its three tables, Dovecot the list of mailboxes, and that is all.
# (The agent rewrites the files in place, and postmap gives its .db files the same owner and mode.)
chgrp postfix "$D/mailboxes" "$D/domains" "$D/forwards"
chgrp dovecot "$D/users"
chmod 640 "$D/mailboxes" "$D/domains" "$D/forwards" "$D/users"
# On a server set up before: postmap keeps the owner and mode of a .db file that exists, so the
# old world-readable ones go first.
rm -f "$D/mailboxes.db" "$D/domains.db" "$D/forwards.db"
postmap "$D/mailboxes" "$D/domains" "$D/forwards"

# Port 25: take mail for the mailboxes' domains, refuse addresses that do not exist, store through Dovecot.
postconf -e "virtual_mailbox_domains = hash:$D/domains" "virtual_mailbox_maps = hash:$D/mailboxes" "virtual_alias_maps = hash:$D/forwards" \
    "virtual_transport = lmtp:unix:private/dovecot-lmtp" "smtpd_sasl_type = dovecot" "smtpd_sasl_path = private/auth"
# A ~/.forward in an account's home must not start programs or write files when mail for the
# system user arrives: that would run a client's code outside PHP and cron, suspended or not.
postconf -e "allow_mail_to_commands = alias" "allow_mail_to_files = alias"
# The same for a ~/.procmailrc: where procmail is installed, Postfix may hand local mail to it.
postconf -e "mailbox_command ="
# Port 587: mailbox owners send from their mail programs. Encrypted, logged in, and only under
# their own address.
postconf -M "submission/inet=submission inet n - y - - smtpd"
postconf -P "submission/inet/smtpd_tls_security_level=encrypt" "submission/inet/smtpd_sasl_auth_enable=yes" \
    "submission/inet/smtpd_sender_login_maps=hash:$D/mailboxes" \
    "submission/inet/smtpd_sender_restrictions=reject_authenticated_sender_login_mismatch" \
    "submission/inet/smtpd_relay_restrictions=permit_sasl_authenticated,reject"

# Dovecot: only the mailboxes log in, not the server's system users.
sed -i 's/^!include auth-system.conf.ext/#&/' /etc/dovecot/conf.d/10-auth.conf
# Dovecot 2.4 (Debian 13) wants its settings written differently from 2.3 (Debian 12).
case "$(dovecot --version)" in 2.[0-3].*) conf=dovecot.conf ;; *) conf=dovecot-2.4.conf ;; esac
cp "$(dirname "$0")/$conf" /etc/dovecot/conf.d/99-webnoobs.conf
