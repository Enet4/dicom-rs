use clap::Parser;
use dicom_app_common::{ConnectionOptions, TlsOptions, parse_duration_sec};
use dicom_core::{DataElement, VR, dicom_value, header::Tag};
use dicom_dictionary_std::{tags, uids};
use dicom_encoding::TransferSyntax;
use dicom_encoding::transfer_syntax;
use dicom_object::{DefaultDicomObject, StandardDataDictionary, mem::InMemDicomObject};
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::ClientAssociationOptions;
use indicatif::{ProgressBar, ProgressStyle};
use snafu::prelude::*;
use snafu::{Report, Whatever};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::debug;
use tracing::{Level, error, info, warn};
use tracing_subscriber::filter::EnvFilter;
use transfer_syntax::TransferSyntaxIndex;
use walkdir::WalkDir;

mod store_async;
mod store_sync;

/// DICOM C-STORE SCU
#[derive(Debug, Parser)]
#[command(version)]
struct App {
    /// socket address to Store SCP,
    /// optionally with AE title
    /// (example: "STORE-SCP@127.0.0.1:104")
    addr: String,
    /// the DICOM file(s) to store
    #[arg(required = true)]
    files: Vec<PathBuf>,
    /// verbose mode
    #[arg(short = 'v', long = "verbose")]
    verbose: bool,
    /// the calling Application Entity title
    #[arg(long = "calling-ae-title", default_value = "STORE-SCU")]
    calling_ae_title: String,
    /// the called Application Entity title,
    /// overrides AE title in address if present [default: ANY-SCP]
    #[arg(long = "called-ae-title")]
    called_ae_title: Option<String>,
    /// the maximum PDU length accepted by the SCU
    #[arg(
        long = "max-pdu-length",
        default_value = "16378",
        value_parser(clap::value_parser!(u32).range(1018..))
    )]
    max_pdu_length: u32,
    /// fail if not all DICOM files can be transferred
    #[arg(long = "fail-first")]
    fail_first: bool,
    /// fail file transfer if it cannot be done without transcoding
    #[arg(long("never-transcode"))]
    // hide option if transcoding is disabled
    #[cfg_attr(not(feature = "transcode"), arg(hide(true)))]
    never_transcode: bool,
    /// ignore SOP class in presentation context selection
    #[arg(long)]
    ignore_sop_class: bool,
    /// User Identity username
    #[arg(
        long = "username",
        conflicts_with("kerberos_service_ticket"),
        conflicts_with("saml_assertion"),
        conflicts_with("jwt")
    )]
    username: Option<String>,
    /// User Identity password
    #[arg(long = "password", requires("username"))]
    password: Option<String>,
    /// User Identity Kerberos service ticket
    #[arg(
        long = "kerberos-service-ticket",
        conflicts_with("username"),
        conflicts_with("saml_assertion"),
        conflicts_with("jwt")
    )]
    kerberos_service_ticket: Option<String>,
    /// User Identity SAML assertion
    #[arg(
        long = "saml-assertion",
        conflicts_with("username"),
        conflicts_with("kerberos_service_ticket"),
        conflicts_with("jwt")
    )]
    saml_assertion: Option<String>,
    /// User Identity JWT
    #[arg(
        long = "jwt",
        conflicts_with("username"),
        conflicts_with("kerberos_service_ticket"),
        conflicts_with("saml_assertion")
    )]
    jwt: Option<String>,
    /// Dispatch these many service users to send files in parallel
    #[arg(short = 'c', long = "concurrency")]
    concurrency: Option<usize>,

    /// timeout for TCP connection establishment in seconds
    #[arg(
        long = "connect-timeout",
        value_name = "SECS",
        value_parser(parse_duration_sec)
    )]
    connect_timeout: Option<Duration>,
    #[command(flatten, next_help_heading = "Connection Options")]
    connection: ConnectionOptions,
    #[command(flatten, next_help_heading = "TLS Options")]
    tls: TlsOptions,
}

#[derive(Debug)]
struct DicomFile {
    /// File path
    file: PathBuf,
    /// Storage SOP Class UID
    sop_class_uid: String,
    /// Storage SOP Instance UID
    sop_instance_uid: String,
    /// File Transfer Syntax
    file_transfer_syntax: String,
    /// Transfer Syntax selected
    ts_selected: Option<String>,
    /// Presentation Context selected
    pc_selected: Option<dicom_ul::pdu::PresentationContextNegotiated>,
}

#[derive(Debug, Snafu)]
enum Error {
    /// Could not initialize SCU
    Scu {
        source: Box<dicom_ul::association::Error>,
    },

    /// Could not construct DICOM command
    CreateCommand {
        source: Box<dicom_object::WriteError>,
    },

    /// Unsupported file transfer syntax {uid}
    UnsupportedFileTransferSyntax {
        uid: std::borrow::Cow<'static, str>,
    },

    /// Unsupported file
    FileNotSupported,

    /// Error reading a file
    ReadFilePath {
        path: String,
        source: Box<dicom_object::ReadError>,
    },
    /// No matching presentation contexts
    NoPresentationContext,
    /// No TransferSyntax
    NoNegotiatedTransferSyntax,
    /// Transcoding error
    #[cfg(feature = "transcode")]
    Transcode {
        source: dicom_pixeldata::TranscodeError,
    },
    /// Error writing dicom file to buffer
    WriteDataset {
        source: Box<dicom_object::WriteError>,
    },
    ReadDataset {
        source: dicom_object::ReadError,
    },
    MissingAttribute {
        tag: Tag,
        source: dicom_object::AccessError,
    },
    ConvertField {
        tag: Tag,
        source: dicom_core::value::ConvertValueError,
    },
    WriteIO {
        source: std::io::Error,
    },

    #[snafu(display("TLS error: {}", source))]
    Tls {
        source: dicom_app_common::TlsError,
    },
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn get_scu_options<'a>(
    calling_ae_title: String,
    called_ae_title: Option<String>,
    max_pdu_length: u32,
    username: Option<String>,
    password: Option<String>,
    kerberos_service_ticket: Option<String>,
    saml_assertion: Option<String>,
    jwt: Option<String>,
    presentation_contexts: &'a HashSet<(String, String)>,
    #[cfg(feature = "tls")] addr: &str,
    #[cfg(feature = "tls")] tls_options: Option<rustls::ClientConfig>,
) -> ClientAssociationOptions<'a> {
    let mut scu_init = ClientAssociationOptions::new()
        .calling_ae_title(calling_ae_title)
        .max_pdu_length(max_pdu_length);

    #[cfg(feature = "tls")]
    {
        if let Some(tls_options) = tls_options {
            // infer server name from address
            let addr: dicom_ul::AeAddr<String> =
                addr.parse().expect("infallible conversion of AE address");
            // without socket port
            let server_name = addr.socket_addr().split(':').next().unwrap();
            scu_init = scu_init.server_name(server_name).tls_config(tls_options);
        }
    }

    for (storage_sop_class_uid, transfer_syntax) in presentation_contexts {
        scu_init = scu_init.with_presentation_context(storage_sop_class_uid, vec![transfer_syntax]);
    }

    if let Some(called_ae_title) = called_ae_title {
        scu_init = scu_init.called_ae_title(called_ae_title);
    }

    if let Some(username) = username {
        scu_init = scu_init.username(username);
    }

    if let Some(password) = password {
        scu_init = scu_init.password(password);
    }

    if let Some(kerberos_service_ticket) = kerberos_service_ticket {
        scu_init = scu_init.kerberos_service_ticket(kerberos_service_ticket);
    }

    if let Some(saml_assertion) = saml_assertion {
        scu_init = scu_init.saml_assertion(saml_assertion);
    }

    if let Some(jwt) = jwt {
        scu_init = scu_init.jwt(jwt);
    }
    scu_init
}

fn main() {
    let app = App::parse();
    tracing::subscriber::set_global_default(
        tracing_subscriber::FmtSubscriber::builder()
            .with_max_level(Level::INFO)
            .with_env_filter(
                EnvFilter::from_default_env()
                    .add_directive("dicom_app_common=info".parse().unwrap())
                    .add_directive(
                        if app.verbose {
                            "dicom_storescu=debug"
                        } else {
                            "dicom_storescu=info"
                        }
                        .parse()
                        .unwrap(),
                    )
                    .add_directive(
                        if app.verbose {
                            "dicom_app_common=debug"
                        } else {
                            "dicom_app_common=info"
                        }
                        .parse()
                        .unwrap(),
                    ),
            )
            .finish(),
    )
    .whatever_context("Could not set up global logging subscriber")
    .unwrap_or_else(|e: Whatever| {
        eprintln!("[ERROR] {}", Report::from_error(e));
    });
    match app.concurrency {
        Some(0) | None => {
            run(app).unwrap_or_else(|e| {
                error!("{}", Report::from_error(e));
                std::process::exit(-2);
            });
        }
        Some(_concurrency) => {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    run_async().await.unwrap_or_else(|e| {
                        error!("{}", Report::from_error(e));
                        std::process::exit(-2);
                    });
                });
        }
    }
}

fn check_files(
    files: Vec<PathBuf>,
    verbose: bool,
    never_transcode: bool,
) -> (Vec<DicomFile>, HashSet<(String, String)>) {
    let mut checked_files: Vec<PathBuf> = vec![];
    let mut dicom_files: Vec<DicomFile> = vec![];
    let mut presentation_contexts = HashSet::new();

    for file in files {
        if file.is_dir() {
            for file in WalkDir::new(file.as_path())
                .into_iter()
                .filter_map(Result::ok)
                .filter(|f| !f.file_type().is_dir())
            {
                checked_files.push(file.into_path());
            }
        } else {
            checked_files.push(file);
        }
    }

    for file in checked_files {
        if verbose {
            info!("Opening file '{}'...", file.display());
        }

        match check_file(&file) {
            Ok(dicom_file) => {
                presentation_contexts.insert((
                    dicom_file.sop_class_uid.to_string(),
                    dicom_file.file_transfer_syntax.clone(),
                ));

                // also accept uncompressed transfer syntaxes
                // as mandated by the standard
                // (though it might not always be able to fulfill this)
                if !never_transcode {
                    presentation_contexts.insert((
                        dicom_file.sop_class_uid.to_string(),
                        uids::EXPLICIT_VR_LITTLE_ENDIAN.to_string(),
                    ));
                    presentation_contexts.insert((
                        dicom_file.sop_class_uid.to_string(),
                        uids::IMPLICIT_VR_LITTLE_ENDIAN.to_string(),
                    ));
                }

                dicom_files.push(dicom_file);
            }
            Err(_) => {
                warn!("Could not open file {} as DICOM", file.display());
            }
        }
    }

    if dicom_files.is_empty() {
        eprintln!("No supported files to transfer");
        std::process::exit(-1);
    }
    (dicom_files, presentation_contexts)
}

fn run(app: App) -> Result<(), Error> {
    let App {
        addr,
        files,
        verbose,
        calling_ae_title,
        called_ae_title,
        max_pdu_length,
        fail_first,
        mut never_transcode,
        ignore_sop_class,
        username,
        password,
        kerberos_service_ticket,
        saml_assertion,
        jwt,
        concurrency: _,
        connect_timeout,
        connection,
        tls,
    } = app;

    // never transcode if the feature is disabled
    if cfg!(not(feature = "transcode")) {
        never_transcode = true;
    }
    let tls_enabled = tls.enabled;

    #[cfg(not(feature = "tls"))]
    if tls_enabled {
        return Err(Error::Tls {
            source: dicom_app_common::TlsError::TlsSupportNotAvailable,
        });
    }

    #[cfg(feature = "tls")]
    let config = if tls.enabled {
        Some(tls.client_config().context(TlsSnafu)?)
    } else {
        None
    };

    if verbose {
        info!("Establishing association with '{}'...", &addr);
    }
    let (dicom_files, presentation_contexts) = check_files(files, verbose, never_transcode);

    let mut scu_options = get_scu_options(
        calling_ae_title,
        called_ae_title,
        max_pdu_length,
        username,
        password,
        kerberos_service_ticket,
        saml_assertion,
        jwt,
        &presentation_contexts,
        #[cfg(feature = "tls")]
        &addr,
        #[cfg(feature = "tls")]
        config,
    );
    if let Some(timeout) = connection.read_timeout {
        scu_options = scu_options.read_timeout(timeout);
    }
    if let Some(timeout) = connection.write_timeout {
        scu_options = scu_options.write_timeout(timeout);
    }
    if let Some(timeout) = connect_timeout {
        scu_options = scu_options.connection_timeout(timeout);
    }
    let progress_bar;
    if !verbose {
        progress_bar = Some(ProgressBar::new(dicom_files.len() as u64));
        if let Some(pb) = progress_bar.as_ref() {
            pb.set_style(
                ProgressStyle::default_bar()
                    .template("[{elapsed_precise}] {bar:40} {pos}/{len} {wide_msg}")
                    .expect("Invalid progress bar template"),
            );
            pb.enable_steady_tick(Duration::new(0, 480_000_000));
        };
    } else {
        progress_bar = None;
    }

    #[cfg(feature = "tls")]
    if tls_enabled {
        let scu = scu_options
            .establish_with_tls(&addr)
            .map_err(Box::from)
            .context(ScuSnafu)?;
        store_sync::inner(
            scu,
            dicom_files,
            &progress_bar,
            fail_first,
            verbose,
            never_transcode,
            ignore_sop_class,
        )?;
        return Ok(());
    }

    let scu = scu_options
        .establish_with(&addr)
        .map_err(Box::from)
        .context(ScuSnafu)?;
    store_sync::inner(
        scu,
        dicom_files,
        &progress_bar,
        fail_first,
        verbose,
        never_transcode,
        ignore_sop_class,
    )?;
    Ok(())
}

async fn run_async() -> Result<(), Error> {
    let App {
        addr,
        files,
        verbose,
        calling_ae_title,
        called_ae_title,
        max_pdu_length,
        fail_first,
        mut never_transcode,
        ignore_sop_class,
        username,
        password,
        kerberos_service_ticket,
        saml_assertion,
        jwt,
        concurrency,
        connect_timeout,
        connection,
        tls,
    } = App::parse();

    // never transcode if the feature is disabled
    if cfg!(not(feature = "transcode")) {
        never_transcode = true;
    }

    let tls_enabled = tls.enabled;
    #[cfg(not(feature = "tls"))]
    if tls_enabled {
        return Err(Error::Tls {
            source: dicom_app_common::TlsError::TlsSupportNotAvailable,
        });
    }

    #[cfg(feature = "tls")]
    let config = if tls_enabled {
        Some(tls.client_config().context(TlsSnafu)?)
    } else {
        None
    };

    if verbose {
        info!("Establishing association with '{}'...", &addr);
    }
    let (dicom_files, presentation_contexts) =
        tokio::task::spawn_blocking(move || check_files(files, verbose, never_transcode))
            .await
            .unwrap();
    let num_files = dicom_files.len();
    let dicom_files = Arc::new(Mutex::new(dicom_files));
    let mut tasks = tokio::task::JoinSet::new();

    let progress_bar;
    if !verbose {
        progress_bar = Some(Arc::new(Mutex::new(ProgressBar::new(num_files as u64))));
        if let Some(pb) = progress_bar.as_ref() {
            let bar = pb.lock().await;
            bar.set_style(
                ProgressStyle::default_bar()
                    .template("[{elapsed_precise}] {bar:40} {pos}/{len} {wide_msg}")
                    .expect("Invalid progress bar template"),
            );
            bar.enable_steady_tick(Duration::new(0, 480_000_000));
        };
    } else {
        progress_bar = None;
    }

    for _ in 0..concurrency.unwrap_or(1) {
        let pbx = progress_bar.clone();
        let d_files = dicom_files.clone();
        let pc = presentation_contexts.clone();
        let addr = addr.clone();
        let jwt = jwt.clone();
        let saml_assertion = saml_assertion.clone();
        let kerberos_service_ticket = kerberos_service_ticket.clone();
        let username = username.clone();
        let password = password.clone();
        let called_ae_title = called_ae_title.clone();
        let calling_ae_title = calling_ae_title.clone();
        #[cfg(feature = "tls")]
        let tls_config_clone = config.clone();
        let connect_timeout_copy = connect_timeout;
        let read_timeout_copy = connection.read_timeout;
        let write_timeout_copy = connection.write_timeout;
        tasks.spawn(async move {
            let mut scu_options = get_scu_options(
                calling_ae_title,
                called_ae_title,
                max_pdu_length,
                username,
                password,
                kerberos_service_ticket,
                saml_assertion,
                jwt,
                &pc,
                #[cfg(feature = "tls")]
                &addr,
                #[cfg(feature = "tls")]
                tls_config_clone,
            );
            if let Some(timeout) = read_timeout_copy {
                scu_options = scu_options.read_timeout(timeout);
            }
            if let Some(timeout) = write_timeout_copy {
                scu_options = scu_options.write_timeout(timeout);
            }
            if let Some(timeout) = connect_timeout_copy {
                scu_options = scu_options.connection_timeout(timeout);
            }
            #[cfg(feature = "tls")]
            if tls_enabled {
                let scu = scu_options
                    .establish_with_async_tls(&addr)
                    .await
                    .map_err(Box::from)
                    .context(ScuSnafu)?;
                return store_async::inner(
                    scu,
                    d_files,
                    pbx,
                    never_transcode,
                    fail_first,
                    verbose,
                    ignore_sop_class,
                )
                .await;
            }
            let scu = scu_options
                .establish_with_async(&addr)
                .await
                .map_err(Box::from)
                .context(ScuSnafu)?;
            store_async::inner(
                scu,
                d_files,
                pbx,
                never_transcode,
                fail_first,
                verbose,
                ignore_sop_class,
            )
            .await
        });
    }
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                error!("{}", Report::from_error(e));
                if fail_first {
                    std::process::exit(-2)
                }
            }
            Err(e) => {
                error!("{}", Report::from_error(e));
                if fail_first {
                    std::process::exit(-2)
                }
            }
        }
    }

    if let Some(pb) = progress_bar {
        pb.lock().await.finish_with_message("done")
    };

    Ok(())
}
fn store_req_command(
    storage_sop_class_uid: &str,
    storage_sop_instance_uid: &str,
    message_id: u16,
) -> InMemDicomObject<StandardDataDictionary> {
    InMemDicomObject::command_from_element_iter([
        // SOP Class UID
        DataElement::new(
            tags::AFFECTED_SOP_CLASS_UID,
            VR::UI,
            dicom_value!(Str, storage_sop_class_uid),
        ),
        // command field
        DataElement::new(tags::COMMAND_FIELD, VR::US, dicom_value!(U16, [0x0001])),
        // message ID
        DataElement::new(tags::MESSAGE_ID, VR::US, dicom_value!(U16, [message_id])),
        //priority
        DataElement::new(tags::PRIORITY, VR::US, dicom_value!(U16, [0x0000])),
        // data set type
        DataElement::new(
            tags::COMMAND_DATA_SET_TYPE,
            VR::US,
            dicom_value!(U16, [0x0000]),
        ),
        // affected SOP Instance UID
        DataElement::new(
            tags::AFFECTED_SOP_INSTANCE_UID,
            VR::UI,
            dicom_value!(Str, storage_sop_instance_uid),
        ),
    ])
}

fn check_file(file: &Path) -> Result<DicomFile, Error> {
    // Ignore DICOMDIR files until better support is added
    let _ = (file.file_name() != Some(OsStr::new("DICOMDIR")))
        .then_some(false)
        .context(FileNotSupportedSnafu)?;
    let dicom_file = dicom_object::OpenFileOptions::new()
        .read_until(Tag(0x0001, 0x000))
        .open_file(file)
        .map_err(Box::from)
        .context(ReadFilePathSnafu {
            path: file.display().to_string(),
        })?;

    let meta = dicom_file.meta();

    let storage_sop_class_uid = &meta.media_storage_sop_class_uid.trim_end_matches('\0');
    let storage_sop_instance_uid = &meta.media_storage_sop_instance_uid.trim_end_matches('\0');
    let transfer_syntax_uid = &meta.transfer_syntax.trim_end_matches('\0');
    let ts = TransferSyntaxRegistry
        .get(transfer_syntax_uid)
        .with_context(|| UnsupportedFileTransferSyntaxSnafu {
            uid: transfer_syntax_uid.to_string(),
        })?;
    Ok(DicomFile {
        file: file.to_path_buf(),
        sop_class_uid: storage_sop_class_uid.to_string(),
        sop_instance_uid: storage_sop_instance_uid.to_string(),
        file_transfer_syntax: String::from(ts.uid()),
        ts_selected: None,
        pc_selected: None,
    })
}

fn check_presentation_contexts(
    file: &DicomFile,
    pcs: &[dicom_ul::pdu::PresentationContextNegotiated],
    ignore_sop_class: bool,
    never_transcode: bool,
) -> Result<(dicom_ul::pdu::PresentationContextNegotiated, String), Error> {
    debug!("Testing file {file:?}");

    let file_ts = TransferSyntaxRegistry
        .get(&file.file_transfer_syntax)
        .with_context(|| UnsupportedFileTransferSyntaxSnafu {
            uid: file.file_transfer_syntax.to_string(),
        })?;

    // Try to find an exact match for the file's transfer syntax first
    let exact_match_pc = pcs
        .iter()
        .filter(|pc| ignore_sop_class || pc.abstract_syntax == file.sop_class_uid)
        .find(|pc| pc.transfer_syntax == file_ts.uid());

    if let Some(pc) = exact_match_pc {
        return Ok((pc.clone(), pc.transfer_syntax.clone()));
    }

    let pc = pcs.iter().find(|pc| {
        if !ignore_sop_class && pc.abstract_syntax != file.sop_class_uid {
            return false;
        }

        // Check support for this transfer syntax.
        // If it is the same as the file, we're good.
        // Otherwise, uncompressed data set encoding
        // and native pixel data is required on both ends.
        let ts = &pc.transfer_syntax;
        ts == file_ts.uid()
            || TransferSyntaxRegistry
                .get(&pc.transfer_syntax)
                .filter(|ts| file_ts.is_codec_free() && ts.is_codec_free())
                .map(|_| true)
                .unwrap_or(false)
    });

    let pc = match pc {
        Some(pc) => pc,
        None => {
            if never_transcode || !file_ts.can_decode_all() {
                NoPresentationContextSnafu.fail()?
            }

            // Else, if transcoding is possible, we go for it.
            pcs.iter()
                // SOP class
                .filter(|pc| ignore_sop_class || pc.abstract_syntax == file.sop_class_uid)
                // accept explicit VR little endian
                .find(|pc| pc.transfer_syntax == uids::EXPLICIT_VR_LITTLE_ENDIAN)
                .or_else(||
                // accept implicit VR little endian
                pcs.iter()
                    .find(|pc| pc.transfer_syntax == uids::IMPLICIT_VR_LITTLE_ENDIAN))
                .context(NoPresentationContextSnafu)?
        }
    };

    let ts = TransferSyntaxRegistry
        .get(&pc.transfer_syntax)
        .context(NoNegotiatedTransferSyntaxSnafu)?;

    Ok((pc.clone(), String::from(ts.uid())))
}

// transcoding functions

#[cfg(feature = "transcode")]
fn into_ts(
    dicom_file: DefaultDicomObject,
    ts_selected: &TransferSyntax,
    verbose: bool,
) -> Result<DefaultDicomObject, Error> {
    if ts_selected.uid() != dicom_file.meta().transfer_syntax() {
        use dicom_pixeldata::Transcode;
        let mut file = dicom_file;
        if verbose {
            info!(
                "Transcoding file from {} to {}",
                file.meta().transfer_syntax(),
                ts_selected.uid()
            );
        }
        file.transcode(ts_selected).context(TranscodeSnafu)?;
        Ok(file)
    } else {
        Ok(dicom_file)
    }
}

#[cfg(not(feature = "transcode"))]
fn into_ts(
    dicom_file: DefaultDicomObject,
    ts_selected: &TransferSyntax,
    _verbose: bool,
) -> Result<DefaultDicomObject, Error> {
    if ts_selected.uid() != dicom_file.meta().transfer_syntax() {
        panic!("Transcoding feature is disabled, should not have tried to transcode")
    } else {
        Ok(dicom_file)
    }
}

#[cfg(test)]
mod tests {
    use crate::App;
    use clap::CommandFactory;

    #[test]
    fn verify_cli() {
        App::command().debug_assert();
    }
}
