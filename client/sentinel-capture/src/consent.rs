//! Whether Windows lets desktop applications use the microphone.
//!
//! Read from where Settings, Privacy & security, Microphone keeps it. Opening the
//! microphone to find out would show the user that it is in use, and switch a Bluetooth
//! headset to its telephone quality, with no call to explain either.
//!
//! That Windows then does what this says is checked on Windows Server 2022 and 2025 by
//! `client/e2e/microphone-switches.ps1`, one switch at a time.

/// Who turned the microphone off, which is who can turn it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denied {
    /// The user's own switches.
    User,
    /// The switch for the whole PC, which takes an administrator.
    Machine,
    /// The organisation's policy. Settings shows it and changes nothing.
    Policy,
}

/// What the registry says. `None` where there is no such value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Consent {
    /// `LetAppsAccessMicrophone`: 0 is the user's choice, 1 allows, 2 denies. Despite its
    /// name in the policy editor it is not only about Store apps.
    pub policy: Option<u32>,
    /// `ConsentStore\microphone` for the PC. It has a `NonPackaged` key here too, which
    /// Windows takes no notice of.
    pub machine: Option<String>,
    /// The same for the user, and its `NonPackaged` key, which is for desktop applications.
    pub user: [Option<String>; 2],
}

impl Consent {
    /// Only a definite no. A missing value, or one this has never heard of, stops nobody:
    /// calling a PC that records unable to would be as wrong as the reverse.
    pub fn denied(&self) -> Option<Denied> {
        let no = |value: &Option<String>| {
            value.as_ref().is_some_and(|v| v.trim().eq_ignore_ascii_case("deny"))
        };
        match self.policy {
            Some(2) => Some(Denied::Policy),
            // Overrules the switches.
            Some(1) => None,
            _ if no(&self.machine) => Some(Denied::Machine),
            _ if self.user.iter().any(no) => Some(Denied::User),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(app: &str, desktop: &str) -> [Option<String>; 2] {
        [app, desktop].map(|v| (!v.is_empty()).then(|| v.to_string()))
    }

    #[test]
    fn only_a_definite_no_is_one() {
        assert_eq!(Consent::default().denied(), None);
        for value in ["Allow", "Prompt", "", "Denied?", "0"] {
            let c = Consent {
                machine: Some(value.into()),
                user: pair(value, value),
                policy: None,
            };
            assert_eq!(c.denied(), None, "{value}");
        }
        for policy in [0, 1, 3] {
            assert_eq!(Consent { policy: Some(policy), ..Consent::default() }.denied(), None);
        }
    }

    #[test]
    fn either_switch_is_enough_and_the_least_negotiable_is_named() {
        for values in [pair("Deny", "Allow"), pair("Allow", "Deny"), pair("", "deny")] {
            let user = Consent { user: values.clone(), ..Consent::default() };
            assert_eq!(user.denied(), Some(Denied::User));
            let machine = Consent { machine: Some("Deny".into()), ..user };
            assert_eq!(machine.denied(), Some(Denied::Machine));
            for (policy, denied) in [(0, Some(Denied::Machine)), (1, None), (2, Some(Denied::Policy))] {
                assert_eq!(Consent { policy: Some(policy), ..machine.clone() }.denied(), denied);
            }
        }
    }
}
