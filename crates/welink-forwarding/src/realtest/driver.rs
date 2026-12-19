use std::{
    ffi::CStr,
    fs::File,
    mem::size_of,
    os::windows::{ffi::OsStrExt as _, io::AsRawHandle as _},
    path::Path,
    slice,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Security::{
            Cryptography::{
                CertCloseStore, CertFindCertificateInStore, CertFreeCertificateContext,
                CertGetNameStringW, CertOpenStore, CERT_CONTEXT, CERT_FIND_EXISTING,
                CERT_NAME_ATTR_TYPE, CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W,
                CERT_STORE_READONLY_FLAG, CERT_SYSTEM_STORE_LOCAL_MACHINE, X509_ASN_ENCODING,
            },
            WinTrust::{
                WTHelperProvDataFromStateData, WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2,
                WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CACHE_ONLY_URL_RETRIEVAL,
                WTD_CHOICE_FILE, WTD_DISABLE_MD2_MD4, WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
                WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
            },
        },
    },
};

pub(super) fn trusted_publisher(path: &Path, pinned: &File) -> bool {
    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut subject = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path.as_ptr(),
        hFile: pinned.as_raw_handle(),
        ..WINTRUST_FILE_INFO::default()
    };
    let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut subject,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL
            | WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT
            | WTD_DISABLE_MD2_MD4,
        ..WINTRUST_DATA::default()
    };
    // SAFETY: 绝对路径、同一已固定文件的句柄和输入结构在验签与清理期间一直有效。
    let status = unsafe {
        WinVerifyTrust(
            INVALID_HANDLE_VALUE,
            &raw mut policy,
            (&raw mut data).cast(),
        )
    };
    let verified = status == 0
        && !data.hWVTStateData.is_null()
        && approved_signer(data.hWVTStateData) == Some(true);
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: VERIFY 分配的状态由原策略和原数据清理，即使验证失败。
    unsafe {
        WinVerifyTrust(
            INVALID_HANDLE_VALUE,
            &raw mut policy,
            (&raw mut data).cast(),
        )
    };
    verified
}

fn approved_signer(state: HANDLE) -> Option<bool> {
    // SAFETY: 调用方传入仍由 WinVerifyTrust 持有的验证状态，子对象只借用至本函数返回。
    let provider = unsafe { WTHelperProvDataFromStateData(state).as_ref()? };
    if provider.csSigners != 1 {
        return None;
    }
    // SAFETY: 验证结果恰好包含一个签名者；不使用时间戳计数签名者的证书。
    let signer = unsafe { provider.pasSigners.as_ref()? };
    // SAFETY: 签名者的证书链上下文在验证状态清理前有效。
    let chain = unsafe { signer.pChainContext.as_ref()? };
    if signer.dwError != 0 || chain.TrustStatus.dwErrorStatus != 0 || signer.csCertChain < 2 {
        return None;
    }
    if signer.pasCertChain.is_null() {
        return None;
    }
    // SAFETY: WinTrust 提供 csCertChain 个连续证书，首项是签名者，末项是根。
    let certs = unsafe { slice::from_raw_parts(signer.pasCertChain, signer.csCertChain as usize) };
    // SAFETY: 证书由当前验证状态持有，检查空指针后仅借用。
    let (leaf, root) = unsafe {
        (
            certs.first()?.pCert.as_ref()?,
            certs.last()?.pCert.as_ref()?,
        )
    };
    const HUAWEI: &[&str] = &[
        "Huawei Technologies Co., Ltd.",
        "Huawei Technologies Co.,Ltd.",
        "华为技术有限公司",
    ];
    Some(
        subject_is(leaf, c"2.5.4.10", HUAWEI)
            && subject_is(leaf, c"2.5.4.6", &["CN"])
            && machine_auth_root(root),
    )
}

fn subject_is(cert: &CERT_CONTEXT, oid: &CStr, expected: &[&str]) -> bool {
    let mut name = [0u16; 128];
    // SAFETY: OID 是 NUL 结尾的只读字符串，name 是指定长度的 UTF-16 输出缓冲区。
    let len = unsafe {
        CertGetNameStringW(
            cert,
            CERT_NAME_ATTR_TYPE,
            0,
            oid.as_ptr().cast_mut().cast(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    } as usize;
    len > 1
        && len < name.len()
        && expected
            .iter()
            .any(|value| name[..len - 1].iter().copied().eq(value.encode_utf16()))
}

fn machine_auth_root(root: &CERT_CONTEXT) -> bool {
    // 不接受当前用户自行导入的同名根；只与系统维护的本机第三方根存储比对。
    // SAFETY: 固定 NUL 结尾的存储名；以只读方式打开现有存储。
    let store = unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            CERT_SYSTEM_STORE_LOCAL_MACHINE
                | CERT_STORE_OPEN_EXISTING_FLAG
                | CERT_STORE_READONLY_FLAG,
            w!("AuthRoot").cast(),
        )
    };
    if store.is_null() {
        return false;
    }
    // SAFETY: 存储与已验证证书上下文在查找及比对期间均有效。
    let matched = unsafe {
        CertFindCertificateInStore(
            store,
            X509_ASN_ENCODING,
            0,
            CERT_FIND_EXISTING,
            (root as *const CERT_CONTEXT).cast(),
            std::ptr::null(),
        )
    };
    // CERT_FIND_EXISTING 不比较完整编码；不允许仅凭发行者名称和序列号接受根。
    // SAFETY: 两个非空证书上下文持有各自的有效 DER 缓冲区，比较后才释放 matched。
    let equal = unsafe {
        matched.as_ref().is_some_and(|matched| {
            let len = root.cbCertEncoded as usize;
            len != 0
                && matched.cbCertEncoded == root.cbCertEncoded
                && slice::from_raw_parts(matched.pbCertEncoded, len)
                    == slice::from_raw_parts(root.pbCertEncoded, len)
        })
    };
    // SAFETY: 查找成功时独立持有证书引用，先释放它，再关闭存储。
    unsafe {
        if !matched.is_null() {
            CertFreeCertificateContext(matched);
        }
        CertCloseStore(store, 0);
    }
    equal
}
