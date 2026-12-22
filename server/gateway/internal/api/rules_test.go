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
	if err := CheckRuleSet(json.RawMessage(strings.Split(string(sql), "$json$")[1])); err != nil {
		t.Fatalf("the rules every tenant starts with are refused: %v", err)
	}
	rule := func(rest string) string {
		return `{"rules":[{"rule_id":"abusive_language","enabled":true,"severity":"high"` + rest + `}]}`
	}
	for _, good := range []string{rule(""), rule(`,"params":{"terms":{"en":["idiot"]},"note":"ours"}`)} {
		if err := CheckRuleSet(json.RawMessage(good)); err != nil {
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
		if err := CheckRuleSet(json.RawMessage(bad)); err == nil {
			t.Errorf("accepted %s", bad)
		}
	}
	// The pipeline runs patterns in Python. One that it cannot compile stops every call of
	// the tenant, so what Go alone accepts has to be refused as well.
	pattern := func(p string) json.RawMessage {
		quoted, _ := json.Marshal(p)
		return json.RawMessage(rule(`,"params":{"patterns":[` + string(quoted) + `]}`))
	}
	for _, good := range []string{`(?i)\bfir\b`, `(?P<n>a|b)c{2,5}`, `(?i:jail)\s\d-\d`, `[^.?!]{0,60}x`, `\(\?\[\\p`, "कमीने"} {
		if err := CheckRuleSet(pattern(good)); err != nil {
			t.Errorf("%s: %v", good, err)
		}
	}
	for _, bad := range []string{`([unclosed`, `a(?=b)`, `(a)\1`, `\pL`, `\p{Devanagari}`, `\x{41}`, `a\z`,
		`a(?i)b`, `(?<n>a)`, `(?U)a+`, `[[:alpha:]]`, `[a[:alpha:]]`, `(?P<n>a)(?P<n>b)`, `a{,3}`, `^*a`, `\b+a`, `[\W-1]`, ``, `(jail)?`, `jail|`} {
		if err := CheckRuleSet(pattern(bad)); err == nil {
			t.Errorf("accepted the pattern %q", bad)
		}
	}
}
