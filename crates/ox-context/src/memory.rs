//! Closed memory category vocabulary, independent of storage and ownership.

/// The closed project category set, in pinboard render order.
pub const CATEGORIES: [&str; 5] = [
    "PROJECT_RULES",
    "ARCHITECTURE",
    "CONSTRAINTS",
    "CONFIG_VALUES",
    "NAMING",
];

/// The one user-owned category: universal observations about how the user
/// works, independent of any project.
pub const USER_PROFILE: &str = "USER_PROFILE";
/// The user-owned category set.
pub const USER_CATEGORIES: [&str; 1] = [USER_PROFILE];

/// Whether `category` is one a memory may carry, in either owner.
#[must_use]
pub fn is_known_category(category: &str) -> bool {
    CATEGORIES.contains(&category) || USER_CATEGORIES.contains(&category)
}
