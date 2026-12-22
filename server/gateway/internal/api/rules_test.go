package api

import (
	"encoding/json"
	"os"
	"strings"
	"testing"
)

func TestTheShippedRuleSetIsAcceptedAndABrokenOneIsNot(t *testing.T) {
	sql, err := os.ReadFile("../../../../db/migrations/0004_default_rules.up.sql")
	if err != nil {
		t.Fatal(err)
	}
	if err := checkRuleSet(json.RawMessage(strings.Split(string(sql), "$json$")[1])); err != nil {
		t.Fatalf("the rules every tenant starts with are refused: %v", err)
	}
	rule := func(rest string) string {
		return `{"rules":[{"rule_id":"abusive_language","enabled":true,"severity":"high"` + rest + `}]}`
	}
	for _, good := range []string{rule(""), rule(`,"params":{"terms":{"en":["idiot"]},"note":"ours"}`)} {
		if err := checkRuleSet(json.RawMessage(good)); err != nil {
			t.Errorf("%s: %v", good, err)
		}
	}
	for _, bad := range []string{
		`null`, `[]`, `{}`, `{"rules":[]}`, `{"rules":"none"}`,
		`{"rules":[{"rule_id":"abusive_langauge","enabled":true,"severity":"high"}]}`,
		`{"rules":[{"rule_id":"abusive_language","enabled":true,"severity":"severe"}]}`,
		`{"rules":[{"rule_id":"abusive_language","severity":"high"}]}`,
		rule(`,"params":{"terms":{"en":"idiot"}}`), rule(`,"params":{"terms":["idiot"]}`),
		rule(`,"params":{"window_ms":-1}`), rule(`,"params":{"channel":"agent"}`), rule(`,"parms":{}`),
		strings.Replace(rule(""), "{", `{"call_hours":{"start":"8am"},`, 1),
		strings.Replace(rule(""), "{", `{"call_hours":{"start":"20:00"},`, 1),
		strings.Replace(rule(""), "{", `{"call_hours":{"timezone":"Asia/Kolkatta"},`, 1),
		strings.Replace(rule(""), "{", `{"judge_sample_pct":500,`, 1),
	} {
		if err := checkRuleSet(json.RawMessage(bad)); err == nil {
			t.Errorf("accepted %s", bad)
		}
	}
}
