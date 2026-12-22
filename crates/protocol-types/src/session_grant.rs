use serde::{Deserialize, Serialize};

/// What one remote session may do beyond showing the device: its screen, its
/// sound, chat and drawings over the screen.
///
/// The server decides it from the technician's roles and gives it to both
/// ends. The Agent's copy comes over its own connection to the server, and
/// the Agent refuses whatever it does not grant; the viewer's copy only
/// explains that to the technician. The default grants nothing, so a request
/// without a grant only shows the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionGrant {
    /// Using the mouse and keyboard, and everything else that acts on the
    /// device, such as restarting it or blanking its screens.
    pub control: bool,
    /// Sending text, pictures and files copied on the technician's computer
    /// to the device's clipboard.
    pub clipboard_to_device: bool,
    /// Sending what is copied on the device to the technician's clipboard.
    pub clipboard_from_device: bool,
    pub files_to_device: bool,
    pub files_from_device: bool,
    /// Showing the device's background desktop.
    pub background: bool,
}

/// One part of a [`SessionGrant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionCapability {
    Control,
    ClipboardToDevice,
    ClipboardFromDevice,
    FilesToDevice,
    FilesFromDevice,
    Background,
}

impl SessionCapability {
    pub const ALL: [Self; 6] = [
        Self::Control,
        Self::ClipboardToDevice,
        Self::ClipboardFromDevice,
        Self::FilesToDevice,
        Self::FilesFromDevice,
        Self::Background,
    ];

    /// What the technician is told when the session does not grant it. The
    /// website's viewer has the same texts.
    pub fn denied(self) -> &'static str {
        match self {
            Self::Control => "Your role lets you view this device, not control it",
            Self::ClipboardToDevice => {
                "Your role doesn't let you send your clipboard to this device"
            }
            Self::ClipboardFromDevice => "Your role doesn't let you copy from this device",
            Self::FilesToDevice => "Your role doesn't let you send files to this device",
            Self::FilesFromDevice => "Your role doesn't let you receive files from this device",
            Self::Background => "Your role doesn't let you use this device's background desktop",
        }
    }
}

impl SessionGrant {
    /// Everything a session can do.
    pub const FULL: Self = Self {
        control: true,
        clipboard_to_device: true,
        clipboard_from_device: true,
        files_to_device: true,
        files_from_device: true,
        background: true,
    };

    pub fn allows(self, capability: SessionCapability) -> bool {
        match capability {
            SessionCapability::Control => self.control,
            SessionCapability::ClipboardToDevice => self.clipboard_to_device,
            SessionCapability::ClipboardFromDevice => self.clipboard_from_device,
            SessionCapability::FilesToDevice => self.files_to_device,
            SessionCapability::FilesFromDevice => self.files_from_device,
            SessionCapability::Background => self.background,
        }
    }

    /// Allows something that needs all of `required`, or names the first part
    /// that is missing.
    pub fn check(self, required: &[SessionCapability]) -> Result<(), SessionCapability> {
        match required
            .iter()
            .find(|capability| !self.allows(**capability))
        {
            Some(missing) => Err(*missing),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_grant_only_shows_the_device() {
        let grant = serde_json::from_str::<SessionGrant>("{}").unwrap();
        for capability in SessionCapability::ALL {
            assert!(!grant.allows(capability));
            assert!(SessionGrant::FULL.allows(capability));
        }
    }

    #[test]
    fn a_check_needs_every_part() {
        let grant = SessionGrant {
            files_to_device: true,
            ..SessionGrant::default()
        };
        assert_eq!(grant.check(&[]), Ok(()));
        assert_eq!(grant.check(&[SessionCapability::FilesToDevice]), Ok(()));
        assert_eq!(
            grant.check(&[SessionCapability::FilesToDevice, SessionCapability::Control]),
            Err(SessionCapability::Control)
        );
    }
}
