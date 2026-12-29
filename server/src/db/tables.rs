//! Table and column names for `sea-query`. Each enum's `Table` variant is the
//! snake-case table name; the other variants are its columns.
use sea_query::Iden;

/// The migration history table `sqlx` maintains.
#[derive(Iden)]
#[iden = "_sqlx_migrations"]
pub enum SqlxMigrations {
    Table,
    Version,
    Success,
    Checksum,
}

#[derive(Iden)]
pub enum Settings {
    Table,
    Id,
    InstanceName,
    DashboardIdleTimeoutMinutes,
    BlackoutMessage,
    DisplayBorder,
    PreventIdleLock,
    AllowIdleOverride,
    SessionBanner,
    ConnectionNotification,
    BackgroundConnectionNotification,
    ConnectionNotificationMessage,
    IdleDisconnectMinutes,
    AllowIdleDisconnectOverride,
    ClearClipboardOnClose,
    AllowClearClipboardOverride,
    ConnectionApproval,
    ConnectionApprovalMessage,
    ConnectionApprovalTimeoutSeconds,
    ConnectionApprovalLockIdleSeconds,
    ConnectionApprovalRefuseUnanswered,
    CredentialPassthrough,
    QuickSupport,
    RequireTwoFactor,
    PasswordMinLength,
    SessionLifetimeHours,
    UpdateScanIntervalHours,
    TerminalIdleTimeoutMinutes,
    FileTransferLimitMb,
    ApiTokensEnabled,
    ApiTokenMaxLifetimeDays,
    AgentRolloutMode,
    AgentRolloutFirstPercent,
    AgentRolloutVersion,
    AgentRolloutPercent,
    AgentRolloutPaused,
    SmtpHost,
    SmtpPort,
    SmtpSecurity,
    SmtpUsername,
    SmtpPasswordEncrypted,
    SmtpFrom,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden)]
pub enum Users {
    Table,
    Id,
    Email,
    DisplayName,
    PasswordHash,
    PasswordChangedAt,
    Disabled,
    OidcSubject,
    ScimExternalId,
    ScimManaged,
    CreatedAt,
    UpdatedAt,
    LastSignInAt,
}

#[derive(Iden)]
pub enum UserTotp {
    Table,
    UserId,
    SecretEncrypted,
    ConfirmedAt,
    LastUsedStep,
    CreatedAt,
}

#[derive(Iden)]
pub enum UserRecoveryCodes {
    Table,
    Id,
    UserId,
    CodeHash,
    UsedAt,
    CreatedAt,
}

#[derive(Iden)]
pub enum UserPasskeys {
    Table,
    Id,
    UserId,
    CredentialId,
    Name,
    PasskeyJson,
    CreatedAt,
    LastUsedAt,
}

#[derive(Iden)]
pub enum UserSessions {
    Table,
    Id,
    TokenHash,
    UserId,
    AuthMethod,
    CreatedAt,
    LastSeenAt,
    ExpiresAt,
    VerifiedAt,
    Ip,
    UserAgent,
}

#[derive(Iden)]
pub enum Roles {
    Table,
    Id,
    Name,
    Description,
    Builtin,
    AllCompanies,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum RolePermissions {
    Table,
    RoleId,
    Permission,
}

#[derive(Iden)]
pub enum RoleCompanies {
    Table,
    RoleId,
    CompanyId,
}

#[derive(Iden)]
pub enum UserRoles {
    Table,
    UserId,
    RoleId,
}

/// A view: the union of `user_roles` and the roles users hold through
/// identity provider groups.
#[derive(Iden)]
pub enum EffectiveUserRoles {
    Table,
    UserId,
    RoleId,
}

#[derive(Iden)]
pub enum Invitations {
    Table,
    Id,
    TokenHash,
    Email,
    CreatedByUserId,
    CreatedAt,
    ExpiresAt,
    AcceptedAt,
    RevokedAt,
}

#[derive(Iden)]
pub enum InvitationRoles {
    Table,
    InvitationId,
    RoleId,
}

#[derive(Iden)]
pub enum PasswordResets {
    Table,
    Id,
    TokenHash,
    UserId,
    CreatedByUserId,
    CreatedAt,
    ExpiresAt,
    UsedAt,
}

#[derive(Iden)]
pub enum OidcProvider {
    Table,
    Id,
    Enabled,
    DisplayName,
    IssuerUrl,
    ClientId,
    ClientSecretEncrypted,
    Scopes,
    AutoProvision,
    DefaultRoleId,
    RequireVerifiedEmail,
    GroupsClaim,
    UpdatedAt,
}

#[derive(Iden)]
pub enum OidcGroupRoles {
    Table,
    GroupName,
    RoleId,
}

#[derive(Iden)]
pub enum UserOidcGroups {
    Table,
    UserId,
    GroupName,
}

#[derive(Iden)]
pub enum ScimTokens {
    Table,
    Id,
    Name,
    TokenHash,
    CreatedByUserId,
    CreatedAt,
    LastUsedAt,
    RevokedAt,
}

#[derive(Iden)]
pub enum ApiTokens {
    Table,
    Id,
    UserId,
    Name,
    TokenHash,
    PermissionsJson,
    CreatedAt,
    ExpiresAt,
    LastUsedAt,
    LastUsedIp,
}

#[derive(Iden)]
pub enum ScimGroups {
    Table,
    Id,
    DisplayName,
    DisplayNameKey,
    ExternalId,
    RoleId,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum ScimGroupMembers {
    Table,
    GroupId,
    UserId,
}

#[derive(Iden)]
pub enum AuditEvents {
    Table,
    Id,
    ActorUserId,
    ActorLabel,
    Action,
    TargetType,
    TargetId,
    MetadataJson,
    Ip,
    ApiTokenId,
    ApiTokenName,
    CreatedAt,
    Sequence,
}

#[derive(Iden)]
pub enum AuditExports {
    Table,
    Name,
    Sequence,
    DeliveredAt,
}

#[derive(Iden)]
pub enum Companies {
    Table,
    Id,
    Name,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum Agents {
    Table,
    Id,
    Name,
    Platform,
    AuthTokenHash,
    PendingAuthTokenHash,
    PendingAuthTokenEncrypted,
    CreatedByUserId,
    CompanyId,
    CreatedAt,
    UpdatedAt,
    DeletionRequestedAt,
    RolloutBucket,
    AgentVersion,
}

#[derive(Iden)]
pub enum Tags {
    Table,
    Id,
    Name,
    Color,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum DeviceTags {
    Table,
    DeviceId,
    TagId,
    CreatedAt,
}

#[derive(Iden)]
pub enum DeviceNotes {
    Table,
    DeviceId,
    Revision,
    Body,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden, Clone, Copy)]
pub enum DeviceMetrics {
    Table,
    DeviceId,
    Minute,
    CoveredMs,
    CpuPercent,
    CpuPercentMax,
    MemoryUsedBytes,
    MemoryTotalBytes,
    NetworkReceivedBytesPerSecond,
    NetworkSentBytesPerSecond,
    StorageUsedBytes,
    StorageTotalBytes,
}

#[derive(Iden, Clone, Copy)]
pub enum DeviceSystemInfo {
    Table,
    DeviceId,
    CollectedAt,
    ReceivedAt,
    PublicIp,
    OsId,
    OsName,
    OsVersion,
    OsBuild,
    Architecture,
    Manufacturer,
    Model,
    SerialNumber,
    Hostname,
    ApplicationsHash,
    ApplicationCount,
    Details,
}

#[derive(Iden, Clone, Copy)]
pub enum DeviceIpAddresses {
    Table,
    DeviceId,
    Adapter,
    Address,
    PrefixLength,
    MacAddress,
    Kind,
    Network,
}

#[derive(Iden, Clone, Copy)]
pub enum DeviceApplications {
    Table,
    DeviceId,
    Name,
    Version,
    Publisher,
    Architecture,
    InstalledAt,
    UserName,
    Source,
}

/// How many devices have each application name, kept with `device_applications`.
#[derive(Iden, Clone, Copy)]
pub enum SoftwareNames {
    Table,
    Name,
    Devices,
}

/// How many devices have each version of an application from each publisher.
#[derive(Iden, Clone, Copy)]
pub enum SoftwareVersions {
    Table,
    Name,
    Version,
    Publisher,
    Devices,
}

#[derive(Iden, Clone, Copy)]
pub enum DeviceApplicationChanges {
    Table,
    Id,
    DeviceId,
    ObservedAt,
    Change,
    Name,
    Version,
    PreviousVersion,
    Source,
}

#[derive(Iden)]
pub enum AgentInstallTokens {
    Table,
    Id,
    TokenHash,
    CreatedByUserId,
    Platform,
    CompanyId,
    CreatedAt,
    ExpiresAt,
    UsedAt,
    DeviceId,
    ComputerName,
    RedemptionKeyHash,
}

#[derive(Iden, Clone, Copy)]
pub enum DeploymentTokens {
    Table,
    Id,
    Name,
    TokenHash,
    CompanyId,
    CreatedByUserId,
    CreatedAt,
    ExpiresAt,
    MaxUses,
    Uses,
    LastUsedAt,
    RevokedAt,
}

#[derive(Iden, Clone, Copy)]
pub enum DeploymentTokenEnrollments {
    Table,
    TokenId,
    RedemptionKeyHash,
    ComputerName,
    DeviceId,
    CreatedAt,
    RecoverableUntil,
}

#[derive(Iden)]
pub enum QuickSupportSessions {
    Table,
    Id,
    CodeHash,
    CreatedByUserId,
    CompanyId,
    CreatedAt,
    ExpiresAt,
    JoinedAt,
    GuestTokenHash,
    CheckNumber,
    Platform,
    ComputerName,
    UserName,
    System,
    Ip,
    Elevated,
    Enrollment,
}

#[derive(Iden)]
pub enum RemoteHandoffs {
    Table,
    TokenHash,
    DeviceId,
    QuickSupportId,
    UserId,
    StartInBackground,
    Reason,
    HelpRequestId,
    ApiTokenId,
    CreatedAt,
    ExpiresAt,
    UsedAt,
}

#[derive(Iden)]
pub enum RemoteSessions {
    Table,
    Id,
    DeviceId,
    QuickSupportId,
    UserId,
    RecordEncrypted,
    CreatedAt,
    ExpiresAt,
}

#[derive(Iden)]
pub enum ToolboxScripts {
    Table,
    Id,
    OwnerUserId,
    Shared,
    Folder,
    Name,
    Description,
    Language,
    Body,
    TimeoutSeconds,
    Parameters,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden)]
pub enum ToolboxFiles {
    Table,
    Id,
    OwnerUserId,
    Shared,
    Folder,
    Name,
    SizeBytes,
    Sha256,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden)]
pub enum ScriptRuns {
    Table,
    Id,
    DeviceId,
    ScriptId,
    ScriptName,
    Language,
    RequestedByUserId,
    Source,
    RunAs,
    TimeoutSeconds,
    Status,
    RanAs,
    ExitCode,
    Stdout,
    Stderr,
    OutputTruncated,
    Error,
    CreatedAt,
    CompletedAt,
    JobId,
    DeviceUser,
}

#[derive(Iden)]
pub enum FileDeliveries {
    Table,
    Id,
    DeviceId,
    FileId,
    FileName,
    SizeBytes,
    RequestedByUserId,
    Destination,
    Status,
    Path,
    Error,
    CreatedAt,
    CompletedAt,
    JobId,
}

#[derive(Iden)]
pub enum NotificationChannels {
    Table,
    Id,
    Name,
    Kind,
    Enabled,
    Url,
    SecretEncrypted,
    Recipient,
    LastDeliveryAt,
    LastDeliveryError,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum NotificationChannelUsers {
    Table,
    ChannelId,
    UserId,
}

#[derive(Iden)]
pub enum NotificationChannelRoles {
    Table,
    ChannelId,
    RoleId,
}

#[derive(Iden)]
pub enum AlertRules {
    Table,
    Id,
    Name,
    Severity,
    Enabled,
    Condition,
    Threshold,
    ThresholdUnit,
    DurationMinutes,
    NonzeroExitFails,
    UpdateCategory,
    Days,
    Target,
    TagMatch,
    NotifyOnResolve,
    MonitorCheck,
    MonitorIntervalSeconds,
    MonitorTimeoutSeconds,
    MonitorFailures,
    CheckScriptId,
    RemediationAction,
    RemediationScriptId,
    RemediationRunAs,
    RemediationParameters,
    RemediationAttempts,
    RemediationRetryMinutes,
    NotifyWhen,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden)]
pub enum AlertRuleCompanies {
    Table,
    RuleId,
    CompanyId,
}

#[derive(Iden)]
pub enum AlertRuleTags {
    Table,
    RuleId,
    TagId,
}

#[derive(Iden)]
pub enum AlertRuleChannels {
    Table,
    RuleId,
    ChannelId,
}

#[derive(Iden, Clone, Copy)]
pub enum Alerts {
    Table,
    Id,
    RuleId,
    DeviceId,
    Subject,
    State,
    Severity,
    Value,
    Detail,
    ScriptRunId,
    UpdateRunId,
    ApplicationRunId,
    Output,
    Notified,
    RemediationState,
    RemediationAttempts,
    NextRemediationAt,
    Occurrences,
    RaisedAt,
    LastOccurredAt,
    AcknowledgedAt,
    AcknowledgedByUserId,
    AcknowledgedByLabel,
    ResolvedAt,
    ResolvedByUserId,
    ResolvedByLabel,
    Resolution,
}

#[derive(Iden)]
pub enum Jobs {
    Table,
    Id,
    Kind,
    ItemId,
    ItemName,
    Language,
    Body,
    TimeoutSeconds,
    RunAs,
    ParametersEncrypted,
    Destination,
    UpdateCategories,
    Reboot,
    RebootDelayMinutes,
    RebootPostpones,
    RebootPostponeMinutes,
    ApprovalDays,
    SecurityApprovalDays,
    Target,
    TargetLabel,
    Offline,
    ExpiresAt,
    RequestedByUserId,
    ApiTokenId,
    PolicyId,
    PolicyName,
    Scheduled,
    MaintenanceDuringInstall,
    CreatedAt,
    Creating,
    FinishedAt,
}

#[derive(Iden)]
pub enum JobDevices {
    Table,
    JobId,
    DeviceId,
    CompanyId,
    State,
    Detail,
    Result,
    ReportBy,
    UpdatedAt,
}

#[derive(Iden)]
pub enum AutomationPolicies {
    Table,
    Id,
    Name,
    Enabled,
    Action,
    ScriptId,
    RunAs,
    ScriptParameters,
    UpdateCategories,
    Reboot,
    RebootDelayMinutes,
    RebootPostpones,
    RebootPostponeMinutes,
    ApprovalDays,
    SecurityApprovalDays,
    MaintenanceDuringInstall,
    MaintenanceMinutes,
    MaintenanceReason,
    MaintenanceAutomation,
    Target,
    TagMatch,
    TriggerType,
    IntervalMinutes,
    TimeOfDay,
    Weekdays,
    RunAt,
    TimeZone,
    Offline,
    CatchUpHours,
    OwnerUserId,
    NextRunAt,
    IntervalAnchorAt,
    LastRunAt,
    LastJobId,
    LastProblem,
    LastProblemAt,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum AutomationPolicyCompanies {
    Table,
    PolicyId,
    CompanyId,
}

#[derive(Iden)]
pub enum AutomationPolicyDevices {
    Table,
    PolicyId,
    DeviceId,
}

#[derive(Iden)]
pub enum AutomationPolicyTags {
    Table,
    PolicyId,
    TagId,
}

#[derive(Iden)]
pub enum AutomationPolicyChannels {
    Table,
    PolicyId,
    ChannelId,
}

/// The enrollment policies a new device has yet to run.
#[derive(Iden, Clone, Copy)]
pub enum AutomationEnrollments {
    Table,
    DeviceId,
    PolicyId,
    EnrolledAt,
}

#[derive(Iden)]
pub enum DeviceUpdateStatus {
    Table,
    DeviceId,
    Manager,
    Supported,
    ScannedAt,
    ReceivedAt,
    ScanError,
    RebootPending,
    RebootPendingSince,
    PendingHash,
    PendingCount,
    SecurityCount,
    CriticalCount,
    OldestPendingAt,
    BlockedCount,
    LastInstallId,
    LastInstallStatus,
    LastInstallCreatedAt,
    LastInstallCompletedAt,
    LastInstallInstalled,
    LastInstallFailed,
}

#[derive(Iden)]
pub enum DevicePendingUpdates {
    Table,
    DeviceId,
    UpdateId,
    Title,
    Kb,
    Version,
    CurrentVersion,
    Category,
    Severity,
    SizeBytes,
    RebootRequired,
    ReleasedAt,
    Source,
    Packages,
    FirstSeenAt,
    Blocked,
}

/// When any device first reported a version of an update without a release
/// date.
#[derive(Iden)]
pub enum SeenUpdates {
    Table,
    Manager,
    UpdateId,
    Version,
    FirstSeenAt,
    LastSeenAt,
}

/// Blocked updates, and those approved early.
#[derive(Iden, Clone, Copy)]
pub enum UpdateRules {
    Table,
    Id,
    Action,
    MatchKind,
    Pattern,
    PatternVersion,
    Note,
    Target,
    TagMatch,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden, Clone, Copy)]
pub enum UpdateRuleCompanies {
    Table,
    RuleId,
    CompanyId,
}

#[derive(Iden, Clone, Copy)]
pub enum UpdateRuleTags {
    Table,
    RuleId,
    TagId,
}

#[derive(Iden)]
pub enum UpdateRuns {
    Table,
    Id,
    DeviceId,
    Kind,
    RequestedByUserId,
    PolicyName,
    JobId,
    UpdateIds,
    UpdateCategories,
    Reboot,
    RebootDelayMinutes,
    RebootPostpones,
    RebootPostponeMinutes,
    RebootPostponed,
    IncludeBlocked,
    Status,
    Progress,
    ProgressPercent,
    Error,
    Installed,
    Failed,
    Held,
    RebootRequired,
    RebootScheduledAt,
    RebootError,
    CreatedAt,
    CompletedAt,
}

#[derive(Iden)]
pub enum UpdateRunItems {
    Table,
    RunId,
    UpdateId,
    Title,
    Kb,
    Category,
    Outcome,
    Error,
}

#[derive(Iden)]
pub enum WakeRequests {
    Table,
    Id,
    DeviceId,
    RequestedByUserId,
    JobId,
    Status,
    Detail,
    MacAddresses,
    CreatedAt,
    OnlineAt,
}

#[derive(Iden)]
pub enum WakeRelays {
    Table,
    WakeId,
    RelayDeviceId,
    RelayName,
    Broadcast,
    PrefixLength,
    Status,
    SourceAddress,
    Error,
    ReportedAt,
}

#[derive(Iden)]
pub enum MonitorStates {
    Table,
    RuleId,
    DeviceId,
    CheckedAt,
    ReceivedAt,
    Passing,
    Severity,
    Failures,
    Value,
    Detail,
    Output,
}

#[derive(Iden)]
pub enum AlertRemediations {
    Table,
    Id,
    AlertId,
    Attempt,
    Action,
    Target,
    RunAs,
    ScriptRunId,
    Status,
    ExitCode,
    Detail,
    Output,
    RequestedByUserId,
    StartedAt,
    FinishedAt,
}

#[derive(Iden)]
pub enum ReportSchedules {
    Table,
    Id,
    Name,
    Enabled,
    Template,
    Target,
    TagMatch,
    Period,
    StaleDays,
    Frequency,
    TimeOfDay,
    Weekday,
    DayOfMonth,
    TimeZone,
    Emails,
    OwnerUserId,
    NextRunAt,
    LastRunAt,
    LastReportId,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum BackupSettings {
    Table,
    Id,
    Enabled,
    Frequency,
    TimeOfDay,
    Weekday,
    DayOfMonth,
    TimeZone,
    RetentionDays,
    ActiveSince,
    NextRunAt,
    StaleNotifiedAt,
    UpdatedAt,
}

#[derive(Iden)]
pub enum BackupChannels {
    Table,
    ChannelId,
}

#[derive(Iden)]
pub enum BackupRuns {
    Table,
    Id,
    Trigger,
    RequestedBy,
    Status,
    Name,
    SizeBytes,
    Error,
    StartedAt,
    FinishedAt,
}

#[derive(Iden)]
pub enum ReportScheduleCompanies {
    Table,
    ScheduleId,
    CompanyId,
}

#[derive(Iden)]
pub enum ReportScheduleTags {
    Table,
    ScheduleId,
    TagId,
}

#[derive(Iden)]
pub enum ReportScheduleUsers {
    Table,
    ScheduleId,
    UserId,
}

#[derive(Iden)]
pub enum Reports {
    Table,
    Id,
    Template,
    Status,
    Error,
    Trigger,
    ScheduleId,
    ScheduleName,
    RequestedByUserId,
    RequestedByLabel,
    Scope,
    ScopeLabel,
    Period,
    PeriodStart,
    PeriodEnd,
    TimeZone,
    StaleDays,
    CreatedAt,
    StartedAt,
    FinishedAt,
    ExpiresAt,
    SizeBytes,
    Delivery,
    DeliveryDetail,
}

#[derive(Iden)]
pub enum MaintenanceWindows {
    Table,
    Id,
    DeviceId,
    StartsAt,
    EndsAt,
    Reason,
    Automation,
    CreatedByUserId,
    CreatedBy,
    PolicyId,
    PolicyName,
    UpdateRunId,
    EndedByUserId,
    EndedBy,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden, Clone, Copy)]
pub enum CustomFields {
    Table,
    Id,
    FieldKey,
    Label,
    Description,
    FieldType,
    Options,
    AppliesToDevices,
    AppliesToCompanies,
    Position,
    ScriptAccess,
    CreatedAt,
    UpdatedAt,
}

/// `device_field_values` and `company_field_values`, which name their
/// columns alike but for whose value each row holds.
#[derive(Iden, Clone, Copy)]
pub enum FieldValues {
    #[iden = "device_field_values"]
    DeviceTable,
    #[iden = "company_field_values"]
    CompanyTable,
    DeviceId,
    CompanyId,
    FieldId,
    Value,
    ValueEncrypted,
    UpdatedAt,
    UpdatedByUserId,
    UpdatedByRunId,
    UpdatedByScript,
}

/// Credentials for credential passthrough; see [`crate::credentials`].
#[derive(Iden, Clone, Copy)]
pub enum StoredCredentials {
    Table,
    Id,
    CompanyId,
    DeviceId,
    Name,
    NameKey,
    Username,
    PasswordEncrypted,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

/// Devices' security postures; see [`crate::security`].
#[derive(Iden, Clone, Copy)]
pub enum DeviceSecurity {
    Table,
    DeviceId,
    CollectedAt,
    ReceivedAt,
    Hash,
    Antivirus,
    DefinitionsUpdatedAt,
    Firewall,
    Encryption,
    SecureBoot,
    Details,
}

/// The recovery keys devices reported; see [`crate::security`].
#[derive(Iden, Clone, Copy)]
pub enum DeviceRecoveryKeys {
    Table,
    DeviceId,
    KeyId,
    Volume,
    KeyEncrypted,
    FirstReportedAt,
    RemovedAt,
}

/// Local administrator password policies; see [`crate::local_admin`].
#[derive(Iden, Clone, Copy)]
pub enum LocalAdminPolicies {
    Table,
    Id,
    Name,
    Position,
    Enabled,
    Target,
    TagMatch,
    WindowsAccount,
    UnixAccount,
    CreateAccount,
    EnableAccount,
    PasswordLength,
    CharacterSet,
    RotationDays,
    RotateAfterRevealHours,
    Revision,
    CreatedAt,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden, Clone, Copy)]
pub enum LocalAdminPolicyCompanies {
    Table,
    PolicyId,
    CompanyId,
}

#[derive(Iden, Clone, Copy)]
pub enum LocalAdminPolicyTags {
    Table,
    PolicyId,
    TagId,
}

/// Each device's managed local administrator password.
#[derive(Iden, Clone, Copy)]
pub enum LocalAdminDevices {
    Table,
    DeviceId,
    Account,
    Builtin,
    PasswordEncrypted,
    PasswordRotationId,
    PasswordSetAt,
    PolicyId,
    PolicyRevision,
    PendingRotationId,
    PendingPasswordEncrypted,
    PendingState,
    PendingSentAt,
    PendingAccount,
    PendingCreate,
    PendingEnable,
    PendingPolicyId,
    PendingPolicyRevision,
    PendingRevealed,
    RequestedAt,
    RequestedByUserId,
    RotateAfterRevealAt,
    Failures,
    RetryAt,
    LastError,
    UpdatedAt,
}

/// Each rotation of a managed local administrator password.
#[derive(Iden, Clone, Copy)]
pub enum LocalAdminRotations {
    Table,
    Id,
    DeviceId,
    Reason,
    RequestedByUserId,
    PolicyId,
    Account,
    Outcome,
    Error,
    Attempts,
    StartedAt,
    FinishedAt,
}

/// The last password of each account a device's policy managed before another.
#[derive(Iden, Clone, Copy)]
pub enum LocalAdminFormerAccounts {
    Table,
    RotationId,
    DeviceId,
    Account,
    Builtin,
    PasswordEncrypted,
    PasswordSetAt,
    ReplacedAt,
}

#[derive(Iden, Clone, Copy)]
pub enum TraySettings {
    Table,
    Id,
    CompanyId,
    HelpRequests,
    Screenshots,
    ShowDevice,
    Links,
    UpdatedAt,
    UpdatedByUserId,
}

#[derive(Iden, Clone, Copy)]
pub enum TraySettingsChannels {
    Table,
    SettingsId,
    ChannelId,
}

#[derive(Iden, Clone, Copy)]
pub enum HelpRequests {
    Table,
    Id,
    DeviceId,
    UserKey,
    UserName,
    Message,
    Status,
    AskedAt,
    ReceivedAt,
    ClaimedByUserId,
    ClaimedAt,
    ClosedByUserId,
    EndedAt,
}

#[derive(Iden, Clone, Copy)]
pub enum HelpRequestScreenshots {
    Table,
    RequestId,
    JpegEncrypted,
    ExpiresAt,
}

#[derive(Iden, Clone, Copy)]
pub enum SelfServiceItems {
    Table,
    Id,
    Name,
    Description,
    Enabled,
    Kind,
    ScriptId,
    RunAs,
    ScriptParameters,
    ApplicationId,
    Target,
    TagMatch,
    OwnerUserId,
    CreatedAt,
    UpdatedAt,
}

#[derive(Iden, Clone, Copy)]
pub enum SelfServiceItemCompanies {
    Table,
    ItemId,
    CompanyId,
}

#[derive(Iden, Clone, Copy)]
pub enum SelfServiceItemTags {
    Table,
    ItemId,
    TagId,
}
