/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! W3C User-Agent Client Hints derived from the configured `User-Agent`.
//!
//! The network layer (`Sec-CH-UA*` request headers) and the DOM
//! (`navigator.userAgentData`) both take their values from here, so the two can
//! never disagree about what this build claims to be.

/// A brand and its version, as carried by `Sec-CH-UA` and `NavigatorUABrandVersion`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrandVersion {
    pub brand: String,
    pub version: String,
}

/// The client hints of a configured user agent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserAgentClientHints {
    /// The brands with their major versions, in the order `Sec-CH-UA` lists them.
    /// Empty unless the configured user agent identifies itself as Chromium or
    /// Chrome: a build that does not claim to be Chromium claims nothing about
    /// brands at all, the same way a non-Chromium browser sends no `Sec-CH-UA*`.
    pub brands: Vec<BrandVersion>,
    /// The same brands with their full versions, for `UADataValues.fullVersionList`.
    pub full_version_brands: Vec<BrandVersion>,
    pub mobile: bool,
    pub platform: String,
}

/// The greasing brand Chromium pairs with its real brands. Chromium spells this
/// `"Not.A-Brand"` (newer builds `"Not(A:Brand"`); the colon spelling is the one
/// this fork agreed on for LN-C170.
const NOT_A_BRAND: &str = "Not:A-Brand";
const NOT_A_BRAND_VERSION: &str = "24";
const CHROMIUM_BRAND: &str = "Chromium";

impl UserAgentClientHints {
    /// Derive the hints from the configured `User-Agent` and the
    /// `navigator_platform` preference.
    ///
    /// The user agent is authoritative: its product tokens decide the brands and
    /// its operating-system token decides the platform. The platform preference is
    /// only consulted when the user agent carries no operating-system token, which
    /// is how an embedder that customizes the user agent without naming an
    /// operating system still gets a platform.
    pub fn derive(user_agent: &str, configured_platform: &str) -> Self {
        let full_version_brands = chromium_full_version(user_agent)
            .map_or_else(Vec::new, |full_version| brand_versions(&full_version));
        Self {
            brands: major_version_brands(&full_version_brands),
            full_version_brands,
            mobile: is_mobile(user_agent),
            platform: platform(user_agent, configured_platform).to_owned(),
        }
    }

    /// True when this build claims to be Chromium through its user agent.
    pub fn has_chromium_brand(&self) -> bool {
        !self.brands.is_empty()
    }

    /// `Sec-CH-UA`, a list of RFC 8941 dictionary entries
    /// (<https://wicg.github.io/ua-client-hints/#sec-ch-ua>).
    pub fn sec_ch_ua(&self) -> String {
        self.brands
            .iter()
            .map(|brand| {
                format!(
                    "\"{}\";v=\"{}\"",
                    escape_quoted_string(&brand.brand),
                    escape_quoted_string(&brand.version)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `Sec-CH-UA-Mobile` (<https://wicg.github.io/ua-client-hints/#sec-ch-ua-mobile>).
    pub fn sec_ch_ua_mobile(&self) -> &'static str {
        if self.mobile {
            "?1"
        } else {
            "?0"
        }
    }

    /// `Sec-CH-UA-Platform`
    /// (<https://wicg.github.io/ua-client-hints/#sec-ch-ua-platform>).
    pub fn sec_ch_ua_platform(&self) -> String {
        format!("\"{}\"", escape_quoted_string(&self.platform))
    }

    /// The full version of the Chromium brand, for `UADataValues.uaFullVersion`.
    pub fn ua_full_version(&self) -> &str {
        self.full_version_brands
            .iter()
            .find(|brand| brand.brand == CHROMIUM_BRAND)
            .map_or("", |brand| &brand.version)
    }

    /// `UADataValues.formFactors`, which the spec derives from the mobile hint.
    pub fn form_factors(&self) -> Vec<String> {
        vec![if self.mobile { "mobile" } else { "desktop" }.to_owned()]
    }
}

/// The `Chrome/<version>` or `Chromium/<version>` product token, if any.
fn chromium_full_version(user_agent: &str) -> Option<String> {
    for (name, version) in product_tokens(user_agent) {
        if (name.eq_ignore_ascii_case("Chrome") || name.eq_ignore_ascii_case("Chromium"))
            // A product token's version has to start with a digit, otherwise this
            // matched something that is not a version at all.
            && version.starts_with(|c: char| c.is_ascii_digit())
        {
            return Some(version.to_owned());
        }
    }
    None
}

/// The `Token/version` pairs of a user agent. `Google Chrome/134.0.0.0` yields
/// `("Chrome", "134.0.0.0")`, because "Google" is its own token.
fn product_tokens(user_agent: &str) -> impl Iterator<Item = (&str, &str)> {
    user_agent
        .split_whitespace()
        .filter_map(|token| token.split_once('/'))
}

fn brand_versions(full_version: &str) -> Vec<BrandVersion> {
    vec![
        BrandVersion {
            brand: CHROMIUM_BRAND.to_owned(),
            version: full_version.to_owned(),
        },
        BrandVersion {
            brand: NOT_A_BRAND.to_owned(),
            version: NOT_A_BRAND_VERSION.to_owned(),
        },
    ]
}

fn major_version_brands(brands: &[BrandVersion]) -> Vec<BrandVersion> {
    brands
        .iter()
        .map(|brand| BrandVersion {
            brand: brand.brand.clone(),
            version: major_version(&brand.version),
        })
        .collect()
}

fn major_version(version: &str) -> String {
    version
        .split('.')
        .next()
        .filter(|major| !major.is_empty())
        .unwrap_or("0")
        .to_owned()
}

fn is_mobile(user_agent: &str) -> bool {
    let user_agent = user_agent.to_ascii_lowercase();
    user_agent.contains("android") || user_agent.contains("mobile")
}

/// The operating system token of the user agent, falling back to the configured
/// `navigator_platform` preference.
fn platform(user_agent: &str, configured_platform: &str) -> &'static str {
    let user_agent = user_agent.to_ascii_lowercase();
    // Android user agents also carry "Linux", so Android has to be tested first.
    if user_agent.contains("android") {
        return "Android";
    }
    if user_agent.contains("macintosh") || user_agent.contains("mac os x") {
        return "macOS";
    }
    if user_agent.contains("windows") {
        return "Windows";
    }
    if user_agent.contains("linux") || user_agent.contains("x11") {
        return "Linux";
    }
    platform_from_preference(configured_platform).unwrap_or("Unknown")
}

/// Map a `navigator.platform` value onto a `Sec-CH-UA-Platform` value.
fn platform_from_preference(configured_platform: &str) -> Option<&'static str> {
    match configured_platform.to_ascii_lowercase().as_str() {
        "win32" | "windows" | "windows nt" => Some("Windows"),
        "mac" | "macintel" | "macppc" | "macintosh" => Some("macOS"),
        "linux" | "x11" => Some("Linux"),
        "android" => Some("Android"),
        _ => None,
    }
}

/// Escape a string so that it can be used as an RFC 8941 quoted string.
fn escape_quoted_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if character == '"' || character == '\\' {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}