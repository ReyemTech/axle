# Back up and restore

Everything Axle knows lives in its database: projects, agents, tasks with their history,
messages, settings and token hashes. Back up the database and you can rebuild the server.
What is not in the database is configuration you keep yourself: the environment
(`AXL_ADMIN_SECRET`, `AXL_SECRET_KEY`, the GitHub token, `AXL_PUBLIC_URL`, …) and, for
Helm, your values file and Secrets. Keep those with the backup, or a restore comes back
with sealed webhook secrets and stored GitHub credentials it cannot open and a UI nobody can
sign in to.

| Backend | Back up with | Restore |
|---|---|---|
| SQLite | `axl db backup <file>`, `sqlite3 .backup` or `VACUUM INTO`, while the server runs | Stop the server, put the file in place, start |
| Postgres | `pg_dump -Fc` as a superuser or `BYPASSRLS` role | `pg_restore` into an empty database, start |

[Archive export](#archive-export-a-logical-snapshot) and [`axl move`](#axl-move-is-a-migration-not-a-backup)
copy records between running servers; neither replaces a database backup.

## SQLite

The database runs in WAL mode: recent writes sit in `axl.db-wal` until they are folded into
`axl.db`. Copying `axl.db` alone while the server runs can miss them, and copying the
`-wal` or `-shm` file on its own is useless. Use an online backup instead. The easy path is
[`axl db backup`](../cli.md#axl-db-backup), from any machine that can reach the server:

```sh
AXL_ADMIN_SECRET=… axl db backup ~/axl-backup-$(date +%F).db
```

It downloads a consistent copy from the running server (`GET /v1/admin/backup`), checks its
SHA-256 and `PRAGMA integrity_check`, and prints its size and schema version. Without
`AXL_ADMIN_SECRET` it asks you to approve in the browser instead. On the server's own machine,
`DATABASE_URL=sqlite://… axl db backup <file>` copies the file directly, without the server.

SQLite's own tools do the same; both commands below are safe while the server is serving
and produce one self-contained file:

```sh
sqlite3 ~/.axl/axl.db ".backup '$HOME/axl-backup.db'"
# or, compacted:
sqlite3 ~/.axl/axl.db "VACUUM INTO '$HOME/axl-backup.db'"
```

`~/.axl/axl.db` is the local service's database; for a server you run yourself use the path
in its `DATABASE_URL`. `VACUUM INTO` refuses to overwrite an existing file, so give each
backup a new name (a date stamp works). Check a backup with
`sqlite3 axl-backup.db 'PRAGMA integrity_check;'`, which prints `ok`.

To restore, stop the server, replace the file and remove the old sidecars, then start it:

```sh
axl service stop
mv ~/.axl/axl.db ~/.axl/axl.db.before-restore
rm -f ~/.axl/axl.db-wal ~/.axl/axl.db-shm
cp ~/axl-backup.db ~/.axl/axl.db
axl service start
```

### Docker

The image is distroless (no shell, no `sqlite3`). `axl db backup` against the published
port is the simplest backup. Otherwise run it from the host against the volume, or from a
throwaway container that mounts it:

```sh
docker run --rm -v axle-data:/data -v "$PWD":/backup alpine:3.20 \
  sh -c 'apk add -q sqlite && sqlite3 /data/axl.db ".backup /backup/axl-backup.db"'
```

To restore, stop the server and copy the file back into the volume, owned by the image's
`nonroot` user (65532):

```sh
docker stop axle
docker run --rm -v axle-data:/data -v "$PWD":/backup alpine:3.20 \
  sh -c 'rm -f /data/axl.db-wal /data/axl.db-shm && cp /backup/axl-backup.db /data/axl.db && chown 65532:65532 /data/axl.db'
docker start axle
```

### Kubernetes

The chart keeps the database on a PVC named `<release>-data` (`axle-data` for the release
`axle`), mounted at `/data`. The pod has no shell or `sqlite3`, so `kubectl exec` cannot
back it up. Use `axl db backup` through the ingress, or through a port-forward when the
server is not exposed; it needs no downtime:

```sh
kubectl port-forward -n axle deploy/axle 7420:7420 &
AXL_SERVER_URL=http://127.0.0.1:7420 AXL_ADMIN_SECRET=… axl db backup ./axl-backup-$(date +%F).db
```

Restoring still needs the server stopped, so use the helper pod below (step 2b) with the
backup as `axl-backup.db` and no `-wal` file. The alternatives for backing up:

- **A VolumeSnapshot**, if your storage class supports them. A crash-consistent snapshot of
  the volume holds `axl.db` with its `-wal`, which SQLite recovers on the next start.
- **Scale to 0 and copy the files** from a helper pod that mounts the PVC, as below.

The steps assume the release `axle` in the namespace `axle`. For any other release name,
or with `nameOverride`/`fullnameOverride`, replace `deploy/axle`, `claimName: axle-data` and
the label values with the chart's names (`kubectl get deploy,pvc -n <namespace>` lists
them; the install notes print the Deployment's name).

**1. Stop the server and wait until its pod is gone**, then start the helper pod. Where both
pods could mount the volume on one node, the helper can be ready while the server is still
shutting down, so never copy or overwrite anything before the wait loop ends:

```sh
kubectl scale -n axle deploy/axle --replicas=0
while kubectl get pods -n axle -o name \
    -l app.kubernetes.io/name=axle,app.kubernetes.io/instance=axle | grep -q .; do
  sleep 2
done
kubectl apply -n axle -f - <<'EOF'
apiVersion: v1
kind: Pod
metadata:
  name: axle-backup
spec:
  restartPolicy: Never
  securityContext:
    runAsUser: 65532
    runAsGroup: 65532
    fsGroup: 65532
  containers:
    - name: shell
      image: busybox:1.36
      command: ["sleep", "3600"]
      volumeMounts:
        - name: data
          mountPath: /data
  volumes:
    - name: data
      persistentVolumeClaim:
        claimName: axle-data
EOF
kubectl wait -n axle --for=condition=Ready pod/axle-backup
```

The helper pod's `securityContext` matches the chart's default `podSecurityContext` (user,
group and `fsGroup` 65532), so it can read the database and a restored file stays readable
by the server. If you changed `podSecurityContext`, use your values instead.

**2a. To back up**, copy `axl.db` and, when it exists, `axl.db-wal`. After a clean shutdown
SQLite has folded the WAL into `axl.db` and removed it; if it is still there, committed rows
may live only in it, and `axl.db` alone would lose them. Keep the two files together:

```sh
rm -f ./axl-backup.db ./axl-backup.db-wal
kubectl cp axle/axle-backup:/data/axl.db ./axl-backup.db
if kubectl exec -n axle axle-backup -- test -e /data/axl.db-wal; then
  kubectl cp axle/axle-backup:/data/axl.db-wal ./axl-backup.db-wal
fi
```

**2b. To restore**, remove the current files, including the stale `-shm` (SQLite rebuilds it
and replays a WAL on open), then put back every file you saved:

```sh
kubectl exec -n axle axle-backup -- rm -f /data/axl.db /data/axl.db-wal /data/axl.db-shm
kubectl cp ./axl-backup.db axle/axle-backup:/data/axl.db
if [ -e ./axl-backup.db-wal ]; then
  kubectl cp ./axl-backup.db-wal axle/axle-backup:/data/axl.db-wal
fi
```

**3. Delete the helper and start the server again:**

```sh
kubectl delete -n axle pod/axle-backup
kubectl scale -n axle deploy/axle --replicas=1
```

The PVC carries `helm.sh/resource-policy: keep`, so `helm uninstall` leaves it (and the data) in place,
and `argocd.argoproj.io/sync-options: Prune=false`, so an Argo CD automated prune does not delete it.

## Postgres

Every scoped table has **forced** row-level security, so even the role that owns the schema
only sees rows of the scope its transaction names. `pg_dump` turns row security off for its
reads and fails when a policy would still apply:

```text
pg_dump: error: query failed: ERROR:  query would be affected by row-level security policy for table "account_limits"
```

So run `pg_dump` as a superuser or a role with `BYPASSRLS`, never as the owner or the
serving role. It does not stop the server and takes a consistent snapshot:

```sh
pg_dump -Fc -d 'postgres://postgres@db.example.com/axle' -f axle.dump
```

The dump holds every scope in the database. A managed service's snapshots and point-in-time
recovery cover the same data and are a fine alternative.

To restore, create an empty database and restore into it as a superuser. When the target
cluster has the same role names (another database on the same cluster, or a cluster where
you created them first), keep owners and grants as they were:

```sh
createdb -O axle_owner axle_restored
pg_restore -d 'postgres://postgres@db.example.com/axle_restored' axle.dump
```

When the role names differ, drop owners and grants and have the schema owner create the
objects:

```sh
pg_restore --no-owner --no-privileges --role=axle_owner \
  -d 'postgres://postgres@db.example.com/axle_restored' axle.dump
```

Then point the server at the restored database and start it. With the
[migrate/runtime role split](../configuration.md#database_url) (`AXL_MIGRATE_DATABASE_URL`),
the server re-issues its grants to the serving role on every start, so a restore without
privileges serves as soon as it starts. Without the split, the one role in `DATABASE_URL`
must own the restored objects.

Use `pg_dump` and `pg_restore` at least as new as the server. A newer `pg_restore` against
an older server prints `unrecognized configuration parameter "transaction_timeout"` once and
exits 1; that line is harmless, the data is restored.

## Restoring into a newer version

A database backup restores into the same or any newer Axle. On start the server applies the
migrations the backup lacks, forward only, before it serves.

The other direction is refused. A database written by a newer Axle names migrations an
older binary does not have, and the older server stops at start:

```text
axl: migration failed: migration 202701010000 was previously applied but is missing in the resolved migrations
```

Restore such a backup with the Axle version that wrote it, or newer. `tests/migrations.rs`
pins both behaviours. The same holds for a rollback of the server itself: upgrade freely,
but take a backup before an upgrade you might want to undo.

## Archive export: a logical snapshot

`GET /v1/admin/export` streams the whole server as an archive (newline-delimited JSON with a
manifest and counted rows). It needs the owner: the admin secret (`AXL_ADMIN_SECRET`, when
the server has one) or an owner grant, never an agent token.

```sh
curl -fsS -H "X-Axl-Admin-Secret: $AXL_ADMIN_SECRET" \
  https://axle.example.com/v1/admin/export -o axle-$(date +%F).ndjson
```

`POST /v1/admin/import` loads it into an empty server in one transaction. The import needs
exactly the same Axle version and migrations as the export, so an archive restores only into
the version that wrote it. Treat it as a portable, backend-neutral snapshot (SQLite to
Postgres or back), not as your backup.

## `axl move` is a migration, not a backup

[`axl move`](../cli.md#moving-to-another-server) pipes one server's export into another
server's import, then verifies the counts. It copies, never keeps a file, and both servers
must run the same version. It is how you change servers or backends; the source stays as
the rollback.

Neither the archive nor `axl move` carries:

- pending one-time codes and device logins (create new ones);
- generic deploy webhook secrets (rotate each hook on the new server);
- the delivery engine's GitHub cache and health, the outbox and the SQLite search index (rebuilt);
- live session state and rate-limit readings (agents report them again within minutes);
- configuration outside the database: the admin secret, `AXL_SECRET_KEY`, the GitHub token,
  and UI sessions and owner grants, which live in memory.

A database backup carries the first three as well, and loses only what is in memory.

## A restore drill

Run one before you need it, against a throwaway copy, never the live database.

1. Take a backup the way you normally do.
2. Restore it into a new SQLite file or a new Postgres database.
3. Start a second server on it on another port, for example
   `DATABASE_URL=sqlite:///tmp/axl-drill.db AXL_ADMIN_SECRET=… axl serve --bind 127.0.0.1:17420`.
4. Compare record counts with the live server:
   `curl -s -H "X-Axl-Admin-Secret: …" http://127.0.0.1:17420/v1/admin/info`.
5. Check that an existing agent token still works:
   `curl -s -H "Authorization: Bearer $(cat ~/.axl/token)" http://127.0.0.1:17420/v1/whoami`.
6. Stop the drill server and delete the copy.

## Security

A backup holds everything the server does: every message and task body in plain text, the
SHA-256 hash of every agent token, sealed webhook secrets and sealed GitHub credentials
(stored tokens and the GitHub App's secrets; `axl move` archives carry them sealed too, and a
server with another `AXL_SECRET_KEY` reports each as `key_mismatch` until it is stored
again). Store backups encrypted,
restrict who can read them as tightly as the database itself, and expire old ones. See
[security](../security.md).
