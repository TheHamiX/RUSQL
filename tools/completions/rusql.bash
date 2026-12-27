_rusql() {
  local cur="${COMP_WORDS[COMP_CWORD]}"
  local options="--atomic --checkpoint --verify-storage --recovery-report --backup --restore-backup --import --export --vacuum --dump --restore --import-csv --export-csv --agent --mcp --table --write-table --insert-only --preview-only --allow-write --allow-schema --create --max-rows --max-bytes --max-steps --timeout-ms --max-changes --cache-pages --sort-bytes -e --execute -f --file -header -noheader -csv -list -tabs -separator -nullvalue -cmd --help --version"
  if [[ $COMP_CWORD -eq 1 ]]; then
    COMPREPLY=( $(compgen -f -- "$cur") )
  else
    COMPREPLY=( $(compgen -W "$options" -- "$cur") )
  fi
}
complete -F _rusql rusql rusql-migrate rusql-server
