//! Role names as Core spells them vary ("Admin", "admin", "`ROLE_RESPONSABLE`", "Maire"...). A BFF deciding on a role
//! compares normalized names and never a name by hand.
//!
//! The administrator is the exception: it is never recognised by a normalized name, since any administrator can name
//! a custom role "Administrateur" or "`ROLE_admin`". A BFF decides on Core's `is_admin` flag of `GET /api/v1/user/me/`
//! ([`profile_is_admin`]), or on the exact system role name [`ADMIN_ROLE`] ([`is_admin_role`]), the rule of the
//! database (`is_admin()`: that role is unique and cannot be renamed).

use unicode_normalization::UnicodeNormalization;

/// `role` without accents, case, spaces, `_` / `-` nor a `role` prefix: `ROLE_RESPONSABLE` -> `responsable`.
#[must_use]
pub fn role_key(role: &str) -> String {
    let stripped: String = role
        .nfd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    let lowered: String = stripped
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !(c.is_whitespace() || *c == '_' || *c == '-'))
        .collect();
    lowered
        .strip_prefix("role")
        .map_or(lowered.clone(), str::to_owned)
}

/// True when one of `roles` is one of `names`, compared with [`role_key`].
#[must_use]
pub fn has_role<S: AsRef<str>>(roles: &[S], names: &[&str]) -> bool {
    let accepted: Vec<String> = names.iter().map(|name| role_key(name)).collect();
    roles
        .iter()
        .any(|role| accepted.contains(&role_key(role.as_ref())))
}

/// Name of the system administrator role, exactly as Core stores it.
pub const ADMIN_ROLE: &str = "Admin";

/// The roles Core seeds, from the widest to the narrowest.
pub const CORE_ROLES: [&str; 5] = ["Admin", "Maire", "Responsable", "User", "Guest"];

/// Spellings of the Core roles seen in tokens, Core answers and older data, by [`role_key`]. `Admin` only stands for
/// its exact name (see [`canonical_role`]): "Administrateur" or "administrator" are custom roles.
const CORE_ROLE_ALIASES: [(&str, &str); 11] = [
    ("admin", "Admin"),
    ("maire", "Maire"),
    ("mayor", "Maire"),
    ("responsable", "Responsable"),
    ("manager", "Responsable"),
    ("user", "User"),
    ("utilisateur", "User"),
    ("employe", "User"),
    ("employee", "User"),
    ("guest", "Guest"),
    ("invite", "Guest"),
];

/// The Core role a name stands for ("`ROLE_RESPONSABLE`" and " maire " are `Responsable` and `Maire`), or `None` for
/// a custom role. `Admin` is only its exact name: "Administrateur", "admin" or "`ROLE_ADMIN`" are custom roles.
#[must_use]
pub fn canonical_role(role: &str) -> Option<&'static str> {
    let key = role_key(role);
    CORE_ROLE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map(|(_, core)| *core)
        .filter(|core| *core != ADMIN_ROLE || is_admin_role(role))
}

/// The Core roles among `roles`, from the widest to the narrowest, without duplicates.
#[must_use]
pub fn canonical_roles<S: AsRef<str>>(roles: &[S]) -> Vec<&'static str> {
    let found: Vec<&'static str> = roles
        .iter()
        .filter_map(|role| canonical_role(role.as_ref()))
        .collect();
    CORE_ROLES
        .into_iter()
        .filter(|role| found.contains(role))
        .collect()
}

/// True for the system administrator role only, by its exact name ([`ADMIN_ROLE`]): a custom role is never the
/// administrator, whatever its name. Prefer [`profile_is_admin`] when Core's profile is at hand.
#[must_use]
pub fn is_admin_role(role: &str) -> bool {
    role == ADMIN_ROLE
}

/// Core's answer on whether the caller is an administrator: the `is_admin` flag of a `GET /api/v1/user/me/` profile
/// (`is_admin()` in the database). Missing or not a boolean: not an administrator.
#[must_use]
pub fn profile_is_admin(profile: &serde_json::Value) -> bool {
    profile
        .get("is_admin")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// True for Admin, Maire and Responsable: the roles that manage others' work.
#[must_use]
pub fn is_manager_role(role: &str) -> bool {
    matches!(
        canonical_role(role),
        Some("Admin" | "Maire" | "Responsable")
    )
}

/// Role keys that see every task of a project they can see (Maire, Responsable and their aliases), for
/// [`has_role`]. The administrator is not among them, its name being compared exactly: callers add
/// [`is_admin_role`] (or [`profile_is_admin`]).
#[must_use]
pub fn project_task_manager_roles() -> Vec<&'static str> {
    CORE_ROLE_ALIASES
        .iter()
        .filter(|(_, core)| *core != ADMIN_ROLE && is_manager_role(core))
        .map(|(alias, _)| *alias)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_role_names() {
        assert_eq!(role_key("ROLE_RESPONSABLE"), "responsable");
        assert_eq!(role_key(" Employé "), "employe");
        assert_eq!(canonical_role("Admin"), Some("Admin"));
        assert_eq!(canonical_role("custom"), None);
        assert!(!has_role(&["User"], &["Admin", "Maire"]));
        assert_eq!(
            canonical_roles(&["user", "admin", "Admin", "x"]),
            ["Admin", "User"]
        );
        assert!(is_admin_role("Admin"));
        assert!(is_manager_role("mayor"));
        assert!(!is_manager_role("guest"));
        assert_eq!(
            project_task_manager_roles(),
            ["maire", "mayor", "responsable", "manager"]
        );
    }

    #[test]
    fn mair_1313_a_role_named_like_the_administrator_is_not_one() {
        for name in [
            "Administrateur",
            "administrator",
            "ROLE_admin",
            "admin",
            "ADMIN",
            " Admin ",
        ] {
            assert!(!is_admin_role(name), "{name:?}");
            assert_eq!(canonical_role(name), None, "{name:?}");
            assert!(!is_manager_role(name), "{name:?}");
        }
        assert!(is_admin_role(ADMIN_ROLE));
        assert!(is_manager_role(ADMIN_ROLE));
    }

    #[test]
    fn mair_1313_profile_is_admin_reads_core_flag_only() {
        use serde_json::json;
        assert!(profile_is_admin(
            &json!({ "role": "Agent", "is_admin": true })
        ));
        assert!(!profile_is_admin(
            &json!({ "role": "Administrateur", "roles": ["Admin"], "is_admin": false })
        ));
        assert!(!profile_is_admin(&json!({ "role": "Admin" })));
        assert!(!profile_is_admin(&json!({ "is_admin": "true" })));
        assert!(!profile_is_admin(&json!(null)));
    }
}
