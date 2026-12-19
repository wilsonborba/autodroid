#!/usr/bin/env bash
set -euo pipefail

# PostgreSQL migration runner for AutoDroid v2.
# Applies migrations/postgres/*.sql in sorted order using psql -v ON_ERROR_STOP=1.
# Never prints passwords or full connection URLs containing credentials.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEFAULT_REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

ENV_FILE="$DEFAULT_REPO_DIR/.env"
MIGRATIONS_DIR="$DEFAULT_REPO_DIR/migrations/postgres"
DRY_RUN=false
ASSUME_YES=false
ENV_FILE_EXPLICIT=false

log_info() { printf '[INFO] %s\n' "$*"; }
log_err() { printf '[ERROR] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Options:
  --env-file FILE        Optional .env file with DATABASE_URL or DB_* vars (default: <repo>/.env).
  --migrations-dir DIR   PostgreSQL migrations directory (default: <repo>/migrations/postgres).
  --dry-run              Validate config and list SQL files without calling psql.
  --yes, -y              Apply migrations without interactive confirmation.
  -h, --help             Show this help message and exit.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --env-file) [[ $# -ge 2 ]] || { log_err "--env-file requires a value."; exit 1; }; ENV_FILE="$2"; ENV_FILE_EXPLICIT=true; shift 2 ;;
        --env-file=*) ENV_FILE="${1#*=}"; ENV_FILE_EXPLICIT=true; shift ;;
        --migrations-dir) [[ $# -ge 2 ]] || { log_err "--migrations-dir requires a value."; exit 1; }; MIGRATIONS_DIR="$2"; shift 2 ;;
        --migrations-dir=*) MIGRATIONS_DIR="${1#*=}"; shift ;;
        --dry-run) DRY_RUN=true; shift ;;
        --yes|-y) ASSUME_YES=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) log_err "Unknown option: $1"; usage >&2; exit 1 ;;
    esac
done

strip_outer_quotes() {
    local val="$1"
    if [[ ${#val} -ge 2 ]]; then
        if [[ "$val" == \"*\" ]] || [[ "$val" == \'*\' ]]; then
            val="${val:1:${#val}-2}"
        fi
    fi
    printf '%s' "$val"
}

load_env_safely() {
    if [[ ! -f "$ENV_FILE" ]]; then
        if [[ "$ENV_FILE_EXPLICIT" == true ]]; then
            log_err "Specified env file not found: $ENV_FILE"
            exit 1
        fi
        return 0
    fi

    local line key value
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%$'\r'}"
        case "$line" in
            ""|\#*) continue ;;
            export\ *) line="${line#export }" ;;
        esac
        if [[ "$line" != *=* ]]; then
            continue
        fi
        key="${line%%=*}"
        value="$(strip_outer_quotes "${line#*=}")"
        case "$key" in
            DATABASE_URL|DB_HOST|DB_PORT|DB_USER|DB_PASSWORD|DB_NAME|DB_SSLMODE)
                if [[ -z "${!key+x}" || -z "${!key}" ]]; then
                    export "$key=$value"
                fi
                ;;
            *) ;;
        esac
    done < "$ENV_FILE"
}

redact_database_url() {
    local raw="$1"
    local scheme_rest host_port_path host_port db_name host port

    case "$raw" in
        postgres://*|postgresql://*) ;;
        *)
            printf 'invalid-url'
            return 1
            ;;
    esac

    scheme_rest="${raw#*://}"
    if [[ "$scheme_rest" == *@* ]]; then
        host_port_path="${scheme_rest##*@}"
    else
        host_port_path="$scheme_rest"
    fi

    host_port="${host_port_path%%/*}"
    db_name="${host_port_path#*/}"
    db_name="${db_name%%\?*}"

    if [[ -z "$host_port" || "$host_port_path" != */* || -z "$db_name" ]]; then
        printf 'invalid-url'
        return 1
    fi

    if [[ "$host_port" == *:* ]]; then
        host="${host_port%%:*}"
        port="${host_port##*:}"
    else
        host="$host_port"
        port="5432"
    fi

    printf 'postgres://%s:%s/%s' "$host" "$port" "$db_name"
}

resolve_pg_connection() {
    PG_MODE=""
    SAFE_TARGET=""

    if [[ -n "${DATABASE_URL:-}" ]]; then
        if ! SAFE_TARGET="$(redact_database_url "${DATABASE_URL}")"; then
            log_err "Invalid DATABASE_URL. Expected postgres://user:password@host:port/database."
            exit 1
        fi
        PG_MODE="url"
        return 0
    fi

    local any_split=false
    local var
    for var in DB_HOST DB_PORT DB_USER DB_PASSWORD DB_NAME DB_SSLMODE; do
        if [[ -n "${!var:-}" ]]; then
            any_split=true
            break
        fi
    done

    if [[ "$any_split" == false ]]; then
        log_err "No PostgreSQL configuration found. Set DATABASE_URL or all five DB_HOST, DB_PORT, DB_USER, DB_PASSWORD, DB_NAME."
        exit 1
    fi

    local -a missing=()
    for var in DB_HOST DB_PORT DB_USER DB_PASSWORD DB_NAME; do
        if [[ -z "${!var:-}" ]]; then
            missing+=("$var")
        fi
    done
    if [[ ${#missing[@]} -gt 0 ]]; then
        log_err "Incomplete PostgreSQL configuration. Missing: ${missing[*]}"
        exit 1
    fi

    if ! [[ "$DB_PORT" =~ ^[0-9]+$ ]] || (( DB_PORT < 1 || DB_PORT > 65535 )); then
        log_err "Invalid DB_PORT value. Expected an integer between 1 and 65535."
        exit 1
    fi

    SAFE_TARGET="postgres://${DB_HOST}:${DB_PORT}/${DB_NAME}"
    PG_MODE="split"
}

collect_migrations() {
    if [[ ! -d "$MIGRATIONS_DIR" ]]; then
        log_err "Migrations directory not found: $MIGRATIONS_DIR"
        exit 1
    fi

    MIGRATION_FILES=()
    local file
    while IFS= read -r file; do
        MIGRATION_FILES+=("$file")
    done < <(find "$MIGRATIONS_DIR" -maxdepth 1 -type f -name '*.sql' | LC_ALL=C sort)

    if [[ ${#MIGRATION_FILES[@]} -eq 0 ]]; then
        log_err "No SQL migration files found in $MIGRATIONS_DIR"
        exit 1
    fi
}

confirm_apply() {
    if [[ "$ASSUME_YES" == true ]]; then
        return 0
    fi
    if [[ ! -t 0 ]]; then
        log_err "Refusing to apply migrations non-interactively without --yes (or use --dry-run)."
        exit 1
    fi

    local reply
    read -r -p "Apply ${#MIGRATION_FILES[@]} migration file(s) to $SAFE_TARGET? [y/N]: " reply || reply=""
    case "$reply" in
        y|Y|yes|YES) return 0 ;;
        *)
            log_info "Migration cancelled."
            exit 0
            ;;
    esac
}

run_psql_file() {
    local sql_file="$1"
    if [[ "$PG_MODE" == "url" ]]; then
        psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f "$sql_file"
    else
        local -a ssl_env=()
        if [[ -n "${DB_SSLMODE:-}" ]]; then
            ssl_env+=("PGSSLMODE=$DB_SSLMODE")
        fi
        env "PGPASSWORD=$DB_PASSWORD" ${ssl_env[@]+"${ssl_env[@]}"} \
            psql -h "$DB_HOST" -p "$DB_PORT" -U "$DB_USER" -d "$DB_NAME" -v ON_ERROR_STOP=1 -f "$sql_file"
    fi
}

main() {
    load_env_safely
    resolve_pg_connection
    collect_migrations

    log_info "Target database: $SAFE_TARGET"
    log_info "Migrations directory: $MIGRATIONS_DIR"
    log_info "Migration files (${#MIGRATION_FILES[@]}):"
    local f
    for f in "${MIGRATION_FILES[@]}"; do
        log_info "  - $(basename "$f")"
    done

    if [[ "$DRY_RUN" == true ]]; then
        log_info "[dry-run] Validation passed. No SQL was executed."
        exit 0
    fi

    if ! command -v psql >/dev/null 2>&1; then
        log_err "'psql' client is required to apply migrations."
        exit 1
    fi

    confirm_apply

    for f in "${MIGRATION_FILES[@]}"; do
        log_info "Applying $(basename "$f") ..."
        run_psql_file "$f"
    done

    log_info "All ${#MIGRATION_FILES[@]} migration file(s) applied cleanly."
}

main
