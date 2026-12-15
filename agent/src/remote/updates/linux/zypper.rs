//! zypper, on openSUSE and SUSE Linux Enterprise. A scan refreshes the
//! repositories and reads two lists in zypper's XML output: the patches
//! the computer needs (`list-patches`), which SUSE publishes for each fix
//! with a category, a severity, a restart flag and a release date, and the
//! packages with a newer version (`list-updates`). A package that a needed
//! patch upgrades to the same version is left out, since installing the
//! patch installs it; which packages those are comes from the patches'
//! conflicts (`info -t patch`). Every other package update, such as one
//! from a repository without patches, is listed on its own.
//!
//! An install installs chosen patches (`install -t patch`) and upgrades
//! chosen packages (`update`). Everything is `patch` and then `update`, or
//! on Tumbleweed and Slowroll `dist-upgrade`, the only upgrade openSUSE
//! supports for its rolling releases. Installed versions come from rpm, and
//! whether a patch went in from listing the patches again.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::Context;
use meshrmm_protocol::{
    PendingUpdate, UpdateCategory, UpdateInstallItem, UpdateItemOutcome, UpdateSeverity,
};

use super::super::Progress;
use super::super::process::{Output, find, run};
use super::{needs_reboot, outcomes, packages, rpm};

const REFRESH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const QUERY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);

/// zypper's exit codes (zypper's `src/main.h`).
const LOCKED: i32 = 7;
const UPDATE_NEEDED: i32 = 100;
const SECURITY_UPDATE_NEEDED: i32 = 101;
const REBOOT_NEEDED: i32 = 102;
/// zypper updated itself and must run again for the rest.
const RESTART_NEEDED: i32 = 103;
const REPOSITORIES_SKIPPED: i32 = 106;
const SCRIPT_FAILED: i32 = 107;

/// How patch IDs start, to tell them from packages.
const PATCH: &str = "patch:";

/// How long zypper waits for another program, such as YaST or PackageKit,
/// to let go of the package database (libzypp's `ZYPP_LOCK_TIMEOUT`).
const LOCK_WAIT_SECONDS: &str = "600";

/// Runs zypper with `args` after the options every run uses: it asks
/// nothing and takes the default answers.
fn zypper(args: &[&str], timeout: Duration) -> anyhow::Result<Output> {
    let zypper = find(&["zypper"]).context("zypper isn't installed")?;
    let mut all = vec!["--non-interactive"];
    all.extend_from_slice(args);
    run(
        &zypper,
        &all,
        &[("ZYPP_LOCK_TIMEOUT", LOCK_WAIT_SECONDS)],
        timeout,
    )
}

/// Why zypper failed, in words.
fn failure(what: &str, output: &Output) -> anyhow::Error {
    if output.code == Some(LOCKED) {
        anyhow::anyhow!(
            "{what}: another program, such as YaST or PackageKit, is using zypper; try again later"
        )
    } else {
        anyhow::anyhow!("{what}: {}", output.complaint())
    }
}

/// Whether a query ran: zypper says with 100 and 101 that updates are
/// needed.
fn queried(output: &Output) -> bool {
    matches!(
        output.code,
        Some(0 | UPDATE_NEEDED | SECURITY_UPDATE_NEEDED)
    )
}

/// Whether an install ran to the end: zypper says with its own codes that
/// a restart is needed, that it must run again, that a repository was
/// skipped, or that a package's script failed after installing it.
fn committed(output: &Output) -> bool {
    matches!(
        output.code,
        Some(0 | REBOOT_NEEDED | RESTART_NEEDED | REPOSITORIES_SKIPPED | SCRIPT_FAILED)
    )
}

pub(super) fn scan() -> anyhow::Result<Vec<PendingUpdate>> {
    let refresh = zypper(&["refresh"], REFRESH_TIMEOUT)?;
    if !matches!(refresh.code, Some(0 | REPOSITORIES_SKIPPED)) {
        return Err(failure("Could not refresh the repositories", &refresh));
    }
    let patches = needed_patches()?;
    let listed = zypper(&["--no-refresh", "--xmlout", "list-updates"], QUERY_TIMEOUT)?;
    if !queried(&listed) {
        return Err(failure("Could not list the package updates", &listed));
    }
    let mut updates = parse_package_updates(&listed.stdout);
    // Without the patches' contents a package is listed beside its patch;
    // nothing is lost.
    if !patches.is_empty() {
        let mut args = vec!["--no-refresh", "info", "-t", "patch"];
        args.extend(patches.iter().map(|patch| &patch.id[PATCH.len()..]));
        match zypper(&args, QUERY_TIMEOUT) {
            Ok(output) if queried(&output) => {
                let fixed = parse_patch_conflicts(&output.stdout);
                updates.retain(|update| !patched(update, &fixed));
            }
            Ok(output) => tracing::warn!(
                error = output.complaint(),
                "could not read what the needed patches update"
            ),
            Err(error) => {
                tracing::warn!(error = ?error, "could not read what the needed patches update")
            }
        }
    }
    if updates
        .iter()
        .any(|update| update.current_version.is_none())
        && let Ok(installed) = rpm::installed_versions()
    {
        for update in &mut updates {
            if update.current_version.is_none() {
                update.current_version = installed
                    .get(&update.id)
                    .and_then(|versions| versions.last().cloned());
            }
        }
    }
    let mut all = patches;
    all.extend(updates);
    Ok(all)
}

/// The patches the computer needs.
fn needed_patches() -> anyhow::Result<Vec<PendingUpdate>> {
    let output = zypper(&["--no-refresh", "--xmlout", "list-patches"], QUERY_TIMEOUT)?;
    if !queried(&output) {
        return Err(failure("Could not list the patches", &output));
    }
    Ok(parse_patches(&output.stdout))
}

pub(super) fn install(
    chosen: &[&PendingUpdate],
    everything: bool,
    progress: &Progress,
) -> anyhow::Result<Vec<UpdateInstallItem>> {
    let (chosen_patches, chosen_packages): (Vec<&PendingUpdate>, Vec<&PendingUpdate>) = chosen
        .iter()
        .partition(|update| update.id.starts_with(PATCH));
    let mut patch_output = None;
    let mut package_output = None;
    if everything && rolling() {
        progress.report("Upgrading the distribution".to_owned(), None);
        let output = again_after_restart(&["dist-upgrade", "--auto-agree-with-licenses"])?;
        if output.code == Some(LOCKED) {
            return Err(failure("Could not install the updates", &output));
        }
        package_output = Some(output);
    } else {
        if !chosen_patches.is_empty() {
            progress.report(
                format!("Installing {}", patches(chosen_patches.len())),
                None,
            );
            let output = if everything {
                again_after_restart(&["patch", "--with-interactive", "--auto-agree-with-licenses"])?
            } else {
                let mut args = vec!["install", "--auto-agree-with-licenses", "-t", "patch"];
                args.extend(
                    chosen_patches
                        .iter()
                        .map(|update| &update.id[PATCH.len()..]),
                );
                again_after_restart(&args)?
            };
            if output.code == Some(LOCKED) {
                return Err(failure("Could not install the updates", &output));
            }
            patch_output = Some(output);
        }
        if !chosen_packages.is_empty() {
            progress.report(
                format!(
                    "Downloading and installing {}",
                    packages(chosen_packages.len())
                ),
                None,
            );
            let mut args = vec!["update", "--auto-agree-with-licenses"];
            if !everything {
                args.extend(chosen_packages.iter().map(|update| update.id.as_str()));
            }
            let output = again_after_restart(&args)?;
            if output.code == Some(LOCKED) && patch_output.is_none() {
                return Err(failure("Could not install the updates", &output));
            }
            package_output = Some(output);
        }
    }

    let mut items = Vec::new();
    if !chosen_patches.is_empty() {
        let still_needed = needed_patches()?
            .into_iter()
            .map(|patch| patch.id)
            .collect::<HashSet<_>>();
        let output = patch_output.as_ref().or(package_output.as_ref());
        items.extend(chosen_patches.iter().map(|patch| {
            let went_in = !still_needed.contains(&patch.id);
            UpdateInstallItem {
                id: patch.id.clone(),
                title: patch.title.clone(),
                kb: None,
                category: patch.category,
                outcome: if went_in {
                    UpdateItemOutcome::Installed
                } else {
                    UpdateItemOutcome::Failed
                },
                error: (!went_in).then(|| match output {
                    Some(output) if !committed(output) => output.complaint(),
                    _ => "The package manager didn't install it.".to_owned(),
                }),
                reboot_required: went_in && patch.reboot_required,
            }
        }));
    }
    if !chosen_packages.is_empty() {
        let installed = rpm::installed_versions()?;
        if let Some(output) = package_output.as_ref().or(patch_output.as_ref()) {
            items.extend(outcomes(&chosen_packages, &installed, &as_judged(output)));
        }
    }
    // In the order they were chosen.
    let order = chosen
        .iter()
        .enumerate()
        .map(|(index, update)| (update.id.as_str(), index))
        .collect::<HashMap<_, _>>();
    items.sort_by_key(|item| order.get(item.id.as_str()).copied());
    Ok(items)
}

/// Runs zypper with `args` until it no longer says it updated itself and
/// must run again for the rest (twice more at most).
fn again_after_restart(args: &[&str]) -> anyhow::Result<Output> {
    let mut output = zypper(args, INSTALL_TIMEOUT)?;
    for _ in 0..2 {
        if output.code != Some(RESTART_NEEDED) {
            break;
        }
        output = zypper(args, INSTALL_TIMEOUT)?;
    }
    Ok(output)
}

/// `output` with the exit codes that mean zypper finished as success, for
/// [`outcomes`], which reads any other code as the reason a package didn't
/// install.
fn as_judged(output: &Output) -> Output {
    Output {
        code: if committed(output) {
            Some(0)
        } else {
            output.code
        },
        stdout: output.stdout.clone(),
        stderr: output.stderr.clone(),
    }
}

/// "1 patch" or "3 patches".
fn patches(count: usize) -> String {
    if count == 1 {
        "1 patch".to_owned()
    } else {
        format!("{count} patches")
    }
}

/// Whether this is a rolling openSUSE, which is updated only as a whole
/// with `dist-upgrade`.
fn rolling() -> bool {
    let text = std::fs::read_to_string("/etc/os-release")
        .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
        .unwrap_or_default();
    is_rolling(&text)
}

fn is_rolling(os_release: &str) -> bool {
    let release = crate::remote::system_info::linux::parse_os_release(os_release);
    matches!(
        release.get("ID").map(String::as_str),
        Some("opensuse-tumbleweed" | "opensuse-slowroll")
    )
}

/// Whether `update`, a package, is upgraded to its new version by a needed
/// patch, from the patches' (`name.arch`, version) pairs.
fn patched(update: &PendingUpdate, fixed: &HashSet<(String, String)>) -> bool {
    let Some(version) = &update.version else {
        return false;
    };
    fixed.contains(&(update.id.clone(), version.clone()))
        || fixed.contains(&(update.title.clone(), version.clone()))
}

/// The needed patches in `zypper --xmlout list-patches` output. While a
/// patch for zypper itself is needed, zypper lists that one under
/// `update-list` and the rest under `blocked-update-list`; both are read.
fn parse_patches(text: &str) -> Vec<PendingUpdate> {
    let mut patches = Vec::new();
    for element in xml::parse(text).iter().flat_map(|root| root.find("update")) {
        if element.attribute("kind") != Some("patch")
            || element.attribute("status") != Some("needed")
        {
            continue;
        }
        let Some(name) = element.attribute("name").filter(|name| !name.is_empty()) else {
            continue;
        };
        let id = format!("{PATCH}{name}");
        if patches.iter().any(|patch: &PendingUpdate| patch.id == id) {
            continue;
        }
        let summary = element.child_text("summary");
        patches.push(PendingUpdate {
            id,
            title: summary.unwrap_or(name).to_owned(),
            kb: None,
            version: None,
            current_version: None,
            category: if element.attribute("category") == Some("security") {
                UpdateCategory::Security
            } else {
                UpdateCategory::Other
            },
            severity: element
                .attribute("severity")
                .and_then(UpdateSeverity::from_vendor),
            size_bytes: None,
            reboot_required: element.attribute("restart") == Some("true"),
            released_at_unix_ms: element
                .child("issue-date")
                .and_then(|date| date.attribute("time_t"))
                .and_then(|time| time.parse::<i64>().ok())
                .filter(|time| *time > 0)
                .map(|time| time * 1000),
            source: Some(name.to_owned()),
        });
    }
    patches
}

/// The packages with a newer version in `zypper --xmlout list-updates`
/// output, by `name.arch`.
fn parse_package_updates(text: &str) -> Vec<PendingUpdate> {
    let mut updates = Vec::new();
    for element in xml::parse(text).iter().flat_map(|root| root.find("update")) {
        if element.attribute("kind") != Some("package") {
            continue;
        }
        let (Some(name), Some(edition), Some(arch)) = (
            element.attribute("name").filter(|name| !name.is_empty()),
            element
                .attribute("edition")
                .filter(|edition| !edition.is_empty()),
            element.attribute("arch").filter(|arch| !arch.is_empty()),
        ) else {
            continue;
        };
        updates.push(PendingUpdate {
            id: format!("{name}.{arch}"),
            title: name.to_owned(),
            kb: None,
            version: Some(edition.to_owned()),
            current_version: element.attribute("edition-old").map(str::to_owned),
            category: UpdateCategory::Other,
            severity: None,
            size_bytes: None,
            reboot_required: needs_reboot(name),
            released_at_unix_ms: None,
            source: element
                .child("source")
                .and_then(|source| source.attribute("alias"))
                .map(str::to_owned),
        });
    }
    updates
}

/// The (`name.arch`, version) of each package the patches in `zypper info
/// -t patch` output upgrade, from their conflicts: a patch conflicts with
/// the versions before the one it installs (`openssh.x86_64 <
/// 9.6p1-150600.3.3.1`). One conflict is on the property's line; several
/// follow it, indented, after their count (`Conflicts : [4]`), and may be
/// wrapped at spaces. Conflicts on source packages are skipped.
fn parse_patch_conflicts(text: &str) -> HashSet<(String, String)> {
    let mut words = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            if inside {
                words.extend(line.split_whitespace());
            }
            continue;
        }
        inside = false;
        if let Some((key, value)) = line.split_once(':')
            && key.trim() == "Conflicts"
        {
            inside = true;
            let value = value.trim();
            if !value.starts_with('[') {
                words.extend(value.split_whitespace());
            }
        }
    }
    words
        .windows(3)
        .filter(|window| window[1] == "<")
        .filter(|window| !window[0].contains(':'))
        .map(|window| (window[0].to_owned(), window[2].to_owned()))
        .collect()
}

/// Just enough XML for zypper's output, which is generated and plain: no
/// CDATA, no namespaces, and the five named entities.
mod xml {
    #[derive(Debug, Default)]
    pub(super) struct Element {
        name: String,
        attributes: Vec<(String, String)>,
        children: Vec<Element>,
        text: String,
    }

    impl Element {
        pub(super) fn attribute(&self, name: &str) -> Option<&str> {
            self.attributes
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        pub(super) fn child(&self, name: &str) -> Option<&Element> {
            self.children.iter().find(|child| child.name == name)
        }

        /// The text of the child `name`, trimmed, if it has any.
        pub(super) fn child_text(&self, name: &str) -> Option<&str> {
            self.child(name)
                .map(|child| child.text.trim())
                .filter(|text| !text.is_empty())
        }

        /// Every element named `name` at any depth below, in document
        /// order.
        pub(super) fn find<'a>(&'a self, name: &'a str) -> Vec<&'a Element> {
            let mut found = Vec::new();
            for child in &self.children {
                if child.name == name {
                    found.push(child);
                }
                found.extend(child.find(name));
            }
            found
        }
    }

    /// The document as one element holding the top-level ones. What isn't
    /// well-formed is read as far as it goes: an unclosed element ends with
    /// the text, a stray end tag is ignored, and a `<` that starts no tag is
    /// text.
    pub(super) fn parse(text: &str) -> Option<Element> {
        let mut stack = vec![Element::default()];
        let mut rest = text;
        while let Some(open) = rest.find('<') {
            let content = unescape(&rest[..open]);
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&content);
            }
            rest = &rest[open..];
            let skip_to =
                |rest: &str, end: &str| rest.find(end).map_or(rest.len(), |at| at + end.len());
            if rest.starts_with("<?") {
                rest = &rest[skip_to(rest, "?>")..];
            } else if rest.starts_with("<!--") {
                rest = &rest[skip_to(rest, "-->")..];
            } else if rest.starts_with("<!") {
                rest = &rest[skip_to(rest, ">")..];
            } else if let Some(tag) = rest.strip_prefix("</") {
                let end = tag.find('>').unwrap_or(tag.len());
                let name = tag[..end].trim();
                if let Some(depth) = stack.iter().rposition(|element| element.name == name)
                    && depth > 0
                {
                    while stack.len() > depth {
                        close(&mut stack);
                    }
                }
                rest = &tag[(end + 1).min(tag.len())..];
            } else if let Some((element, empty, length)) = start_tag(&rest[1..]) {
                rest = &rest[1 + length..];
                if empty {
                    stack.last_mut()?.children.push(element);
                } else {
                    stack.push(element);
                }
            } else {
                // Not a tag: text.
                stack.last_mut()?.text.push('<');
                rest = &rest[1..];
            }
        }
        let content = unescape(rest);
        stack.last_mut()?.text.push_str(&content);
        while stack.len() > 1 {
            close(&mut stack);
        }
        stack.pop()
    }

    fn close(stack: &mut Vec<Element>) {
        if let Some(element) = stack.pop()
            && let Some(parent) = stack.last_mut()
        {
            parent.children.push(element);
        }
    }

    /// The element a start tag opens (after its `<`), whether it is empty
    /// (`/>`), and the tag's length up to and with its `>`.
    fn start_tag(text: &str) -> Option<(Element, bool, usize)> {
        let mut quote = None;
        let end = text.char_indices().find_map(|(at, c)| {
            match (quote, c) {
                (None, '"' | '\'') => quote = Some(c),
                (Some(open), _) if open == c => quote = None,
                (None, '>') => return Some(at),
                _ => {}
            }
            None
        })?;
        let inside = &text[..end];
        let (inside, empty) = match inside.strip_suffix('/') {
            Some(inside) => (inside, true),
            None => (inside, false),
        };
        let name_end = inside
            .find(|c: char| c.is_whitespace())
            .unwrap_or(inside.len());
        let mut element = Element {
            name: inside[..name_end].to_owned(),
            ..Element::default()
        };
        if element.name.is_empty() {
            return None;
        }
        let mut rest = &inside[name_end..];
        loop {
            rest = rest.trim_start();
            let Some(equals) = rest.find('=') else {
                break;
            };
            let key = rest[..equals].trim().to_owned();
            rest = rest[equals + 1..].trim_start();
            let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
                break;
            };
            let Some(close) = rest[1..].find(quote) else {
                break;
            };
            element
                .attributes
                .push((key, unescape(&rest[1..1 + close])));
            rest = &rest[close + 2..];
        }
        Some((element, empty, end + 1))
    }

    fn unescape(text: &str) -> String {
        if !text.contains('&') {
            return text.to_owned();
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            let Some(end) = rest.find(';').filter(|end| *end <= 10) else {
                out.push('&');
                rest = &rest[1..];
                continue;
            };
            let entity = &rest[1..end];
            let character = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => entity
                    .strip_prefix("#x")
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                    .and_then(char::from_u32),
            };
            match character {
                Some(character) => {
                    out.push(character);
                    rest = &rest[end + 1..];
                }
                None => {
                    out.push('&');
                    rest = &rest[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn elements_attributes_and_text_are_read() {
            let root = parse(
                "<?xml version='1.0'?>\n<stream><!-- note --><a x=\"1 &amp; 2\" y='&lt;b&gt;'>one<b/>two &#x263A;</a><c>unclosed",
            )
            .unwrap();
            let a = root.find("a")[0];
            assert_eq!(a.attribute("x"), Some("1 & 2"));
            assert_eq!(a.attribute("y"), Some("<b>"));
            assert_eq!(a.text, "onetwo \u{263A}");
            assert_eq!(a.children.len(), 1);
            assert_eq!(root.find("c")[0].text, "unclosed");
            let odd = parse("<a>1 < 2</b><c x=\"y\"/></a>").unwrap();
            assert_eq!(odd.find("a")[0].text, "1 < 2");
            assert_eq!(odd.find("c")[0].attribute("x"), Some("y"));
            assert_eq!(unescape("a & b &bogus; &#38;"), "a & b &bogus; &");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `zypper --xmlout list-patches` on openSUSE Leap 15.6, as zypper
    /// 1.14 writes it: each element on a line of its own.
    const LEAP_PATCHES: &str = r#"<?xml version='1.0'?>
<stream>
<message type="info">Loading repository data...</message>
<message type="info">Reading installed packages...</message>
<update-status version="0.6">
<update-list>
<update kind="patch" name="openSUSE-SLE-15.6-2025-1092" edition="1" arch="noarch" status="needed" category="security" severity="important" pkgmanager="false" restart="false" interactive="false">
<summary>Security update for openssh</summary>
<description>This update for openssh fixes the following issues:

- CVE-2025-26465: MitM attack against openssh&apos;s VerifyHostKeyDNS-enabled client (bsc#1237040).
- CVE-2025-26466: DoS attack against OpenSSH&apos;s client and server (bsc#1237041).
</description>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
<issue-date time_t="1740128455" text="2025-02-21T09:00:55 UTC"/>
<issue-list>
<issue type="bugzilla" id="1237040"><title>VUL-0: CVE-2025-26465: openssh: MitM attack</title><href>https://bugzilla.suse.com/1237040</href></issue>
<issue type="cve" id="CVE-2025-26465"><title>CVE-2025-26465</title><href>https://www.suse.com/security/cve/CVE-2025-26465/</href></issue>
</issue-list>
</update>
<update kind="patch" name="openSUSE-SLE-15.6-2025-1110" edition="1" arch="noarch" status="needed" category="security" severity="important" pkgmanager="false" restart="true" interactive="false">
<summary>Security update for the Linux Kernel</summary>
<description>The SUSE Linux Enterprise 15 SP6 kernel was updated to receive various security bugfixes.</description>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
<issue-date time_t="1742889600" text="2025-03-25T08:00:00 UTC"/>
</update>
<update kind="patch" name="openSUSE-SLE-15.6-2025-1003" edition="1" arch="noarch" status="needed" category="recommended" severity="moderate" pkgmanager="false" restart="false" interactive="false">
<summary>Recommended update for timezone</summary>
<description>This update for timezone fixes the following issues:
- Update to 2025a</description>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
<issue-date time_t="1737100800" text="2025-01-17T08:00:00 UTC"/>
</update>
<update kind="patch" name="openSUSE-SLE-15.6-2024-4321" edition="1" arch="noarch" status="applied" category="security" severity="low" pkgmanager="false" restart="false" interactive="false">
<summary>Security update for curl</summary>
</update>
</update-list>
</update-status>
</stream>
"#;

    /// The same while a patch for zypper itself is needed, which zypper
    /// lists alone, the rest blocked behind it; each update on one line, as
    /// zypper's newer XML writer leaves out the line breaks.
    const BLOCKED_PATCHES: &str = r#"<?xml version='1.0'?>
<stream>
<update-status version="0.6">
<update-list>
<update kind="patch" name="SUSE-SLE-Module-Basesystem-15-SP6-2025-1200" edition="1" arch="noarch" status="needed" category="recommended" severity="moderate" pkgmanager="true" restart="false" interactive="false"><summary>Recommended update for libzypp, zypper</summary><description>libzypp was updated &lt;3.</description><license/><source url="https://updates.suse.com/SUSE/Updates/SLE-Module-Basesystem/15-SP6/x86_64/update?abc" alias="Basesystem_Module_15_SP6_x86_64:SLE-Module-Basesystem15-SP6-Updates"/><issue-date time_t="1743000000" text="2025-03-26T14:40:00 UTC"/></update></update-list>
<blocked-update-list>
<update kind="patch" name="SUSE-SLE-Module-Basesystem-15-SP6-2025-1180" edition="1" arch="noarch" status="needed" category="security" severity="critical" pkgmanager="false" restart="false" interactive="false"><summary>Security update for libxml2</summary><description/><license/><source url="https://updates.suse.com/SUSE/Updates/SLE-Module-Basesystem/15-SP6/x86_64/update?abc" alias="Basesystem_Module_15_SP6_x86_64:SLE-Module-Basesystem15-SP6-Updates"/><issue-date time_t="1742900000" text="2025-03-25T10:53:20 UTC"/></update>
<update kind="patch" name="SUSE-SLE-Module-Basesystem-15-SP6-2025-1181" edition="1" arch="noarch" status="needed" category="optional" severity="unspecified" pkgmanager="false" restart="false" interactive="false"><summary/><description/><license/></update>
</blocked-update-list>
</update-status>
</stream>
"#;

    /// `zypper --xmlout list-updates` on openSUSE Leap 15.6.
    const LEAP_UPDATES: &str = r#"<?xml version='1.0'?>
<stream>
<message type="info">Loading repository data...</message>
<message type="info">Reading installed packages...</message>
<update-status version="0.6">
<update-list>
<update kind="package" name="openssh" edition="9.6p1-150600.6.18.1" arch="x86_64" edition-old="9.6p1-150600.6.15.1">
<summary>Secure Shell Client and Server (Remote Login Program)</summary>
<description>SSH (Secure Shell) is a program for logging into and executing commands on a remote machine.</description>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
</update>
<update kind="package" name="openssh-clients" edition="9.6p1-150600.6.18.1" arch="x86_64" edition-old="9.6p1-150600.6.15.1">
<summary>SSH (Secure Shell) client applications</summary>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
</update>
<update kind="package" name="kernel-default" edition="6.4.0-150600.23.42.2" arch="x86_64" edition-old="6.4.0-150600.23.38.1">
<summary>The Standard Kernel</summary>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
</update>
<update kind="package" name="timezone" edition="2025a-150600.91.6.1" arch="x86_64" edition-old="2024b-150600.91.3.1">
<summary>Timezone Descriptions</summary>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
</update>
<update kind="package" name="ffmpeg-7" edition="7.1.1-1699.1" arch="x86_64" edition-old="7.1-1698.2">
<summary>Set of libraries for working with various multimedia formats</summary>
<license/>
<source url="https://ftp.gwdg.de/pub/linux/misc/packman/suse/openSUSE_Leap_15.6/" alias="packman"/>
</update>
<update kind="package" name="vim-data-common" edition="9.1.1101-150500.20.21.1" arch="noarch">
<summary>Common Data for Vim</summary>
<license/>
<source url="http://download.opensuse.org/update/leap/15.6/sle/" alias="repo-sle-update"/>
</update>
</update-list>
</update-status>
</stream>
"#;

    /// `zypper info -t patch` for two of the patches above: one conflict
    /// on the property's line, several (one wrapped) below it.
    const PATCH_INFO: &str = "Loading repository data...
Reading installed packages...


Information for patch openSUSE-SLE-15.6-2025-1092:
--------------------------------------------------
Repository  : Update repository with updates from SUSE Linux Enterprise 15
Name        : openSUSE-SLE-15.6-2025-1092
Version     : 1
Arch        : noarch
Vendor      : maint-coord@suse.de
Status      : needed
Category    : security
Severity    : important
Created On  : Fri Feb 21 09:00:55 2025
Interactive : ---
Summary     : Security update for openssh
Description :
    This update for openssh fixes the following issues:

    - CVE-2025-26465: MitM attack against openssh's VerifyHostKeyDNS-enabled
    client (bsc#1237040).
Provides    : patch:openSUSE-SLE-15.6-2025-1092 = 1
Conflicts   : [6]
    openssh.x86_64 < 9.6p1-150600.6.18.1
    openssh.noarch < 9.6p1-150600.6.18.1
    openssh-clients.x86_64 < 9.6p1-150600.6.18.1
    openssh-askpass-gnome-with-a-very-long-name-for-wrapping.x86_64 <
    9.6p1-150600.6.18.1
    openssh-server.x86_64 < 9.6p1-150600.6.18.1
    srcpackage:openssh < 9.6p1-150600.6.18.1

Information for patch openSUSE-SLE-15.6-2025-1003:
--------------------------------------------------
Repository  : Update repository with updates from SUSE Linux Enterprise 15
Name        : openSUSE-SLE-15.6-2025-1003
Status      : needed
Summary     : Recommended update for timezone
Description :
    Update to 2025a < 2025b
Provides    : patch:openSUSE-SLE-15.6-2025-1003 = 1
Conflicts   : timezone.x86_64 < 2025a-150600.91.6.1
";

    #[test]
    fn needed_patches_are_listed_with_their_category_severity_and_restart() {
        let patches = parse_patches(LEAP_PATCHES);
        let ids = patches
            .iter()
            .map(|patch| patch.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "patch:openSUSE-SLE-15.6-2025-1092",
                "patch:openSUSE-SLE-15.6-2025-1110",
                "patch:openSUSE-SLE-15.6-2025-1003"
            ],
            "an applied patch isn't pending"
        );
        let ssh = &patches[0];
        assert_eq!(ssh.title, "Security update for openssh");
        assert_eq!(ssh.category, UpdateCategory::Security);
        assert_eq!(ssh.severity, Some(UpdateSeverity::Important));
        assert!(!ssh.reboot_required);
        assert_eq!(ssh.released_at_unix_ms, Some(1_740_128_455_000));
        assert_eq!(ssh.source.as_deref(), Some("openSUSE-SLE-15.6-2025-1092"));
        assert_eq!(ssh.version, None);
        assert!(patches[1].reboot_required);
        assert_eq!(patches[2].category, UpdateCategory::Other);
        assert_eq!(patches[2].severity, Some(UpdateSeverity::Moderate));

        let blocked = parse_patches(BLOCKED_PATCHES);
        assert_eq!(blocked.len(), 3, "blocked patches are pending too");
        assert_eq!(blocked[0].title, "Recommended update for libzypp, zypper");
        assert_eq!(blocked[1].category, UpdateCategory::Security);
        assert_eq!(blocked[1].severity, Some(UpdateSeverity::Critical));
        assert_eq!(blocked[2].severity, None);
        assert_eq!(
            blocked[2].title, "SUSE-SLE-Module-Basesystem-15-SP6-2025-1181",
            "a patch without a summary is called by its name"
        );
        assert!(
            parse_patches("<stream><appletinfo status=\"no-update-repositories\"/></stream>")
                .is_empty()
        );
    }

    #[test]
    fn package_updates_are_read_by_name_and_architecture() {
        let updates = parse_package_updates(LEAP_UPDATES);
        assert_eq!(updates.len(), 6);
        let ssh = &updates[0];
        assert_eq!(ssh.id, "openssh.x86_64");
        assert_eq!(ssh.title, "openssh");
        assert_eq!(ssh.version.as_deref(), Some("9.6p1-150600.6.18.1"));
        assert_eq!(ssh.current_version.as_deref(), Some("9.6p1-150600.6.15.1"));
        assert_eq!(ssh.source.as_deref(), Some("repo-sle-update"));
        assert_eq!(ssh.category, UpdateCategory::Other);
        assert!(!ssh.reboot_required);
        assert!(updates[2].reboot_required, "kernel-default");
        assert_eq!(updates[4].source.as_deref(), Some("packman"));
        assert_eq!(updates[5].id, "vim-data-common.noarch");
        assert_eq!(updates[5].current_version, None);
        // Patches in the same output are no packages.
        assert!(parse_package_updates(LEAP_PATCHES).is_empty());
    }

    #[test]
    fn packages_a_needed_patch_installs_are_left_to_the_patch() {
        let fixed = parse_patch_conflicts(PATCH_INFO);
        assert!(fixed.contains(&("openssh.x86_64".into(), "9.6p1-150600.6.18.1".into())));
        assert!(fixed.contains(&(
            "openssh-askpass-gnome-with-a-very-long-name-for-wrapping.x86_64".into(),
            "9.6p1-150600.6.18.1".into()
        )));
        assert!(fixed.contains(&("timezone.x86_64".into(), "2025a-150600.91.6.1".into())));
        assert!(
            !fixed
                .iter()
                .any(|(name, _)| name.starts_with("srcpackage:")),
            "{fixed:?}"
        );
        assert!(
            !fixed.iter().any(|(name, _)| name == "2025a"),
            "descriptions aren't conflicts: {fixed:?}"
        );
        assert_eq!(fixed.len(), 6);

        let mut updates = parse_package_updates(LEAP_UPDATES);
        updates.retain(|update| !patched(update, &fixed));
        let ids = updates
            .iter()
            .map(|update| update.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "kernel-default.x86_64",
                "ffmpeg-7.x86_64",
                "vim-data-common.noarch"
            ]
        );
    }

    #[test]
    fn exit_codes_and_rolling_releases_are_told_apart() {
        let output = |code| Output {
            code: Some(code),
            stdout: String::new(),
            stderr: "System management is locked by the application with pid 1234 (zypper).\n"
                .into(),
        };
        assert!(queried(&output(101)));
        assert!(!queried(&output(LOCKED)));
        assert!(committed(&output(REBOOT_NEEDED)));
        assert!(committed(&output(SCRIPT_FAILED)));
        assert!(!committed(&output(8)));
        assert_eq!(as_judged(&output(RESTART_NEEDED)).code, Some(0));
        assert!(
            failure("Could not install the updates", &output(LOCKED))
                .to_string()
                .contains("another program, such as YaST or PackageKit")
        );
        assert!(is_rolling(
            "NAME=\"openSUSE Tumbleweed\"\nID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n"
        ));
        assert!(!is_rolling(
            "NAME=\"openSUSE Leap\"\nVERSION=\"15.6\"\nID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n"
        ));
        assert!(!is_rolling(
            "NAME=\"SLES\"\nID=\"sles\"\nID_LIKE=\"suse\"\n"
        ));
        assert_eq!(patches(1), "1 patch");
        assert_eq!(patches(2), "2 patches");
    }
}
