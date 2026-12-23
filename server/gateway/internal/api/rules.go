package api

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"regexp"
	"regexp/syntax"
	"slices"
	"strings"
	"time"
	_ "time/tzdata" // the image need not carry the zone database
)

// ruleSetShape is contracts/schemas/rule_set.json. Params stay open there, and only the
// ones the rule engine reads are checked here.
type ruleSetShape struct {
	CallHours *struct {
		Start    *string `json:"start"`
		End      *string `json:"end"`
		Timezone *string `json:"timezone"`
	} `json:"call_hours"`
	JudgeSamplePct *float64 `json:"judge_sample_pct"`
	Rules          []struct {
		RuleID   string          `json:"rule_id"`
		Enabled  *bool           `json:"enabled"`
		Severity string          `json:"severity"`
		Judge    bool            `json:"judge"`
		Params   json.RawMessage `json:"params"`
	} `json:"rules"`
}

type ruleParams struct {
	Channel         string              `json:"channel"`
	Terms           map[string][]string `json:"terms"`
	AgencyTerms     map[string][]string `json:"agency_terms"`
	DenialTerms     map[string][]string `json:"denial_terms"`
	DisclosureTerms map[string][]string `json:"disclosure_terms"`
	Patterns        []string            `json:"patterns"`
	WindowMS        *uint32             `json:"window_ms"`
	Threshold       *float64            `json:"threshold"`
}

var (
	ruleIDs = []string{"abusive_language", "threat_of_violence", "false_legal_threat",
		"false_seizure_threat", "third_party_disclosure", "outside_call_hours",
		"missing_identification", "no_purpose_disclosure", "excessive_interruption", "repeat_contact"}
	severities = []string{"low", "medium", "high", "critical"}
)

// CheckRuleSet refuses a rule set the pipeline could not run as written. It takes effect on
// the next call, for the whole tenant, and there it fails in silence: an empty list finds
// nothing on any call, and a term given as a string is matched letter by letter.
func CheckRuleSet(definition json.RawMessage) error {
	var rs ruleSetShape
	dec := json.NewDecoder(bytes.NewReader(definition))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&rs); err != nil {
		return err
	}
	if len(rs.Rules) == 0 {
		return errors.New("rules is empty")
	}
	if p := rs.JudgeSamplePct; p != nil && (*p < 0 || *p > 100) {
		return errors.New("judge_sample_pct must be between 0 and 100")
	}
	if h := rs.CallHours; h != nil {
		start, end := "08:00", "19:00"
		if h.Start != nil {
			start = *h.Start
		}
		if h.End != nil {
			end = *h.End
		}
		from, err1 := time.Parse("15:04", start)
		to, err2 := time.Parse("15:04", end)
		if err1 != nil || err2 != nil || len(start) != 5 || len(end) != 5 || !from.Before(to) {
			return errors.New("call_hours needs a start before its end, both as HH:MM")
		}
		if h.Timezone != nil {
			if _, err := time.LoadLocation(*h.Timezone); err != nil || *h.Timezone == "" {
				return fmt.Errorf("unknown time zone %q", *h.Timezone)
			}
		}
	}
	seen := map[string]bool{}
	for _, r := range rs.Rules {
		switch {
		case !slices.Contains(ruleIDs, r.RuleID):
			return fmt.Errorf("unknown rule %q", r.RuleID)
		case seen[r.RuleID]:
			return fmt.Errorf("%s appears twice", r.RuleID)
		case r.Enabled == nil:
			return fmt.Errorf("%s needs enabled", r.RuleID)
		case !slices.Contains(severities, r.Severity):
			return fmt.Errorf("%s: unknown severity %q", r.RuleID, r.Severity)
		}
		seen[r.RuleID] = true
		var p ruleParams
		if len(r.Params) > 0 {
			if err := json.Unmarshal(r.Params, &p); err != nil {
				return fmt.Errorf("%s: %w", r.RuleID, err)
			}
		}
		if p.Channel != "" && p.Channel != "near" && p.Channel != "far" {
			return fmt.Errorf("%s: channel must be near or far", r.RuleID)
		}
		for _, pattern := range p.Patterns {
			if err := checkPattern(pattern); err != nil {
				return fmt.Errorf("%s: pattern %q: %w", r.RuleID, pattern, err)
			}
		}
	}
	return nil
}

// What Go's regular expressions accept and Python's, which run the rules, do not or
// read differently: escapes, POSIX classes, group syntax, and flags that are not at the
// start of the pattern.
var (
	notPython = regexp.MustCompile(`^\\(?:[pPQECz1-9]|x\{)|^\[:\^?[a-z]+:\]|^\{,[0-9]|^\[[^\]]*\\[dDwWsS]-[^\]]`)
	groupOpen = regexp.MustCompile(`^\(\?(?:P<[A-Za-z_]|[ims]*:|[ims]+-[ims]+:)`)
	flagsOpen = regexp.MustCompile(`^\(\?[ims]+\)`)
)

// checkPattern refuses an expression that the pipeline cannot compile, and one that is in
// every sentence. Look-around and backreferences are refused too, although Python has
// them: Go cannot check them, and they can take minutes on a long transcript.
func checkPattern(pattern string) error {
	rx, err := regexp.Compile(pattern)
	if err != nil {
		return err
	}
	if rx.MatchString("") {
		return errors.New("matches an empty text, so it would be found on every call")
	}
	names := map[string]bool{}
	for _, name := range rx.SubexpNames() {
		if name != "" && names[name] {
			return fmt.Errorf("two groups are called %q", name)
		}
		names[name] = true
	}
	if tree, err := syntax.Parse(pattern, syntax.Perl); err != nil || repeatsNothing(tree) {
		return errors.New("repeats something that has no length")
	}
	rest := pattern[len(flagsOpen.FindString(pattern)):]
	for rest != "" {
		if found := notPython.FindString(rest); found != "" {
			return fmt.Errorf("%q is not supported", found)
		}
		if strings.HasPrefix(rest, "(?") && !groupOpen.MatchString(rest) {
			return fmt.Errorf("%.6q is not supported here", rest)
		}
		if rest[0] == '\\' {
			rest = rest[2:]
		} else {
			rest = rest[1:]
		}
	}
	return nil
}

// repeatsNothing finds "^*" and the like, which Python refuses.
func repeatsNothing(re *syntax.Regexp) bool {
	switch re.Op {
	case syntax.OpStar, syntax.OpPlus, syntax.OpQuest, syntax.OpRepeat:
		switch re.Sub[0].Op {
		case syntax.OpEmptyMatch, syntax.OpBeginLine, syntax.OpEndLine, syntax.OpBeginText,
			syntax.OpEndText, syntax.OpWordBoundary, syntax.OpNoWordBoundary:
			return true
		}
	}
	return slices.ContainsFunc(re.Sub, repeatsNothing)
}
