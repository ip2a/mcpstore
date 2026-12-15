# The generator supplies driver, default_stdin and set_value_type.
show_help() {
  local line
  {
    IFS= read -r line # Shebang.
    while IFS= read -r line; do
      case $line in
        '# '*) printf '%s\n' "${line:2}" ;;
        '#') printf '\n' ;;
        *) break ;; # End of the header.
      esac
    done
  } < "${BASH_SOURCE[0]}"
}

usage_error() {
  printf '%s\n' "$1" "Run this tool with --help for usage." >&2
  exit 2
}

fields=()
raw=()
pretty=
local_options=true
while (( $# )); do
  if [[ $local_options == true ]]; then
    case $1 in
      --help) show_help; exit ;;
      --help=*) usage_error '--help takes no value.' ;;
      --) local_options=false; shift; continue ;;
    esac
  fi
  if [[ $1 != --* ]]; then
    (( ${#fields[@]} == 0 )) || usage_error 'Expected an option of the form --name VALUE or --name=VALUE.'
    (( ${#raw[@]} == 0 )) || usage_error 'Pass one JSON object, or use --name VALUE options.'
    raw+=("$1")
    shift
    continue
  fi

  option=${1#--}
  name=${option%%=*}
  [[ -n $name ]] || usage_error 'Expected a name after --.'
  if [[ $local_options == true && $name == pretty ]]; then
    [[ -z $pretty ]] || usage_error 'Duplicate option --pretty.'
    pretty=true
    if [[ $option == *=* ]]; then
      pretty=${option#*=}
    elif [[ ${2-} == true || ${2-} == false ]]; then
      shift
      pretty=$1
    fi
    [[ $pretty == true || $pretty == false ]] || usage_error '--pretty expects true or false.'
    shift
    continue
  fi

  (( ${#raw[@]} == 0 )) || usage_error 'Pass one JSON object, or use --name VALUE options.'
  set_value_type "$name"
  [[ $value_type != json-only ]] || usage_error "Cannot infer the type of --$name. Pass a JSON object on stdin or as a positional argument."
  if [[ $option == *=* ]]; then
    value=${option#*=}
  elif [[ "|$value_type|" == *'|boolean|'* && ( $# == 1 || $2 == --* ) ]]; then
    value=true
  else
    (( $# >= 2 )) && [[ $2 != --* ]] || usage_error "--$name needs a value. Use --$name=VALUE for a value starting with --."
    shift
    value=$1
  fi
  fields+=("$name" "$value_type" "$value")
  shift
done

args=(fs invoke "$0" --entry --)
if [[ $pretty == true ]]; then args+=(--pretty); fi
if (( ${#fields[@]} )); then
  args+=(--fields "${fields[@]}")
elif (( ${#raw[@]} )); then
  args+=("${raw[@]}")
else
  if [[ -t 0 ]]; then
    if [[ $default_stdin == - ]]; then
      printf '%s\n' 'Expected a JSON object on stdin. Enter it and press Ctrl-D, or use {} for a call with no arguments.' >&2
    else
      default_stdin='{}'
    fi
  fi
  args+=("$default_stdin")
fi
exec "$driver" "${args[@]}"
