//! Role names as Core spells them vary ("Admin", "admin", "`ROLE_RESPONSABLE`", "Maire"...). A BFF deciding on a role
//! compares normalized names and never a name by hand.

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

/// The roles Core seeds, from the widest to the narrowest.
pub const CORE_ROLES: [&str; 5] = ["Admin", "Maire", "Responsable", "User", "Guest"];

/// Spellings of the Core roles seen in tokens, Core answers and older data, by [`role_key`].
const CORE_ROLE_ALIASES: [(&str, &str); 13] = [
    ("admin", "Admin"),
    ("administrateur", "Admin"),
    ("administrator", "Admin"),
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

/// The Core role a name stands for ("Administrateur", "`ROLE_ADMIN`" and " admin " are `Admin`), or `None` for a
/// custom role.
#[must_use]
pub fn canonical_role(role: &str) -> Option<&'static str> {
    let key = role_key(role);
    CORE_ROLE_ALIASES
        .iter()
        .find(|(alias, _)| *alias == key)
        .map(|(_, core)| *core)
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

/// True for the administrator role under any of its spellings.
#[must_use]
pub fn is_admin_role(role: &str) -> bool {
    canonical_role(role) == Some("Admin")
}

/// True for Admin, Maire and Responsable: the roles that manage others' work.
#[must_use]
pub fn is_manager_role(role: &str) -> bool {
    matches!(
        canonical_role(role),
        Some("Admin" | "Maire" | "Responsable")
    )
}

/// Role keys that see every task of a project they can see (Admin, Maire, Responsable and their aliases).
#[must_use]
pub fn project_task_manager_roles() -> Vec<&'static str> {
    CORE_ROLE_ALIASES
        .iter()
        .filter(|(alias, _)| is_manager_role(alias))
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
        assert_eq!(canonical_role("Administrateur"), Some("Admin"));
        assert_eq!(canonical_role("custom"), None);
        assert!(has_role(&["ROLE-admin"], &["Admin"]));
        assert!(!has_role(&["User"], &["Admin", "Maire"]));
        assert_eq!(
            canonical_roles(&["user", "admin", "Admin", "x"]),
            ["Admin", "User"]
        );
        assert!(is_admin_role("admin"));
        assert!(is_manager_role("mayor"));
        assert!(!is_manager_role("guest"));
        assert_eq!(
            project_task_manager_roles(),
            [
                "admin",
                "administrateur",
                "administrator",
                "maire",
                "mayor",
                "responsable",
                "manager"
            ]
        );
    }
}
