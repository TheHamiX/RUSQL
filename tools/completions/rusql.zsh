#compdef rusql rusql-migrate rusql-server

_arguments \
  '1:database:_files' \
  '*:option:((\
--atomic --checkpoint --verify-storage --recovery-report --backup \
--restore-backup --import --export --vacuum --dump --restore --agent --mcp \
--table --write-table --insert-only --preview-only --allow-write \
--allow-schema --create --max-rows --max-bytes --max-steps --timeout-ms \
--max-changes --cache-pages --sort-bytes -e --execute -f --file \
-header -noheader -csv -list -tabs -separator -nullvalue -cmd \
--dry-run --in-place --verify --http --listen --token))'
