#!/usr/bin/env bash
# Copy the server's nightly database backups that are not here yet, so a lost server is not lost data.
#   deploy/pull-backups.sh [destination]     (default: /c/portfolio-backups, outside any synced folder)
# Backups are encrypted on the server to a post-quantum age key; each copy is checked here by decrypting it
# with the private key (PORTFOLIO_BACKUP_KEY), which only this PC holds.
# Keeps everything it has copied; the server itself keeps 14 days.
set -euo pipefail

HOST=${PORTFOLIO_HOST:-root@95.216.187.226}
PORT=${PORTFOLIO_SSH_PORT:-2222}
KEY=${PORTFOLIO_SSH_KEY:-$HOME/.ssh/portfolio_ed25519}
BACKUP_KEY=${PORTFOLIO_BACKUP_KEY:-/c/portfolio-keys/backup-pq.key}
AGE=${AGE:-$(command -v age || echo /c/portfolio-keys/bin/age)}
DEST=${1:-/c/portfolio-backups}
SSH=(ssh -i "$KEY" -o IdentitiesOnly=yes -o ConnectTimeout=15 -p "$PORT")

[ -r "$BACKUP_KEY" ] || { echo "backup key $BACKUP_KEY not readable: cannot check the copies" >&2; exit 1; }
mkdir -p "$DEST"
copied=0
for f in $("${SSH[@]}" "$HOST" 'ls /var/backups/portfolio/ | grep -E "^portfolio-[0-9-]+\.sql\.gz\.age$"'); do
  [ -s "$DEST/$f" ] && continue
  scp -q -i "$KEY" -o IdentitiesOnly=yes -P "$PORT" "$HOST:/var/backups/portfolio/$f" "$DEST/$f.part"
  "$AGE" -d -i "$BACKUP_KEY" "$DEST/$f.part" | gzip -t && mv "$DEST/$f.part" "$DEST/$f"
  copied=$((copied + 1))
done
echo "$copied new backup(s) copied; $(ls "$DEST"/portfolio-*.sql.gz.age 2>/dev/null | wc -l) kept in $DEST"
