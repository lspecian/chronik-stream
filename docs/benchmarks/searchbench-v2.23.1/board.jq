# input: [rounds.json, duckdb.json, our r1, r2, r3]
def med: sort | if length%2==1 then .[length/2|floor] else (.[length/2-1]+.[length/2])/2 end;
def gm: map(log) | add/length | exp*1000 | round;
.[0] as $rounds | .[1] as $duck | .[2:] as $ours
| ($duck.query_tags | to_entries | map(select($duck.result[.key][0] != null) | .value.id)) as $duckok
| ($rounds | to_entries | map(.value.queries | to_entries | map(select(all(.value[]; .[0]!=null and .[1]!=null)) | .key))) as $engok
| ($ours[0].query_tags | to_entries | map({key:.value.id, value:.key}) | from_entries) as $idx
| ($duckok | map(select(. as $q | all($engok[]; index([$q])) )) ) as $common
| { common: ($common|length),
    engines: ($rounds | to_entries | map({(.key|sub("otel_logs_1b/";"")): {
        cold: ([$common[] as $q | [.value.queries[$q][][0]] | med] | gm),
        hot:  ([$common[] as $q | [.value.queries[$q][][1]] | med] | gm)}}) | add),
    chronik_answers: ([$common[] as $q | select($idx[$q] != null and ($ours | all(.[]; .result[$idx[$q]][0] != null))) | $q] | length),
    chronik: { cold: ([$common[] as $q | $idx[$q] as $i | [$ours[] | .result[$i][0]] | med] | gm),
               hot:  ([$common[] as $q | $idx[$q] as $i | [$ours[] | [.result[$i][1], .result[$i][2]] | min] | med] | gm) } }
