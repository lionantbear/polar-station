# Read the foreground Codex invocation on the target. Never print command lines.
LC_ALL=C ps -ww -t "$station_tty" -o pgid=,tpgid=,comm=,args= 2>/dev/null |
awk '
$1 == $2 && $3 ~ /(^|\/)codex(-[[:alnum:]_-]+)?$/ {
    count++
    for (i=5; i<=NF; i++) {
        if ($i == "--remote") remote=$(++i)
        else if ($i ~ /^--remote=/) remote=substr($i,10)
        else if ($i == "resume") {
            resume++
            arg=$(++i)
        }
    }
}
END {
    if (count!=1 || resume!=1 || arg=="") exit
    if (remote!="" && remote!=ENVIRON["station_socket"]) printf "different"
    else if (arg=="--last") printf "last"
    else if (arg==ENVIRON["station_thread"]) printf "exact"
    else printf "different"
}'
