use super::*;
use windows_sys::Win32::{
    Foundation::ERROR_ACCESS_DENIED,
    NetworkManagement::IpHelper::IP_ADAPTER_UNICAST_ADDRESS_LH,
    Networking::WinSock::{IpDadStateTentative, AF_INET6},
};

#[test]
fn changing_network_buffer_is_retried_with_requested_capacity() {
    let mut first = true;
    let result = enumerate(|_, bytes| {
        if first {
            first = false;
            *bytes *= 2;
            ERROR_BUFFER_OVERFLOW
        } else {
            assert_eq!(*bytes, 30 * 1024);
            ERROR_NO_DATA
        }
    });
    assert_eq!(result.unwrap(), Vec::<String>::new());
}

#[test]
fn excessive_churn_and_system_errors_do_not_report_an_empty_success() {
    let mut tries = 0;
    assert!(enumerate(|_, bytes| {
        tries += 1;
        *bytes += 1024;
        ERROR_BUFFER_OVERFLOW
    })
    .unwrap_err()
    .contains("111"));
    assert_eq!(tries, 3);
    assert!(enumerate(|_, _| ERROR_ACCESS_DENIED).unwrap_err().contains("5"));
}

#[test]
fn only_current_ipv4_addresses_are_offered_without_duplicates() {
    let mut sockets = [
        socket(AF_INET, [192, 168, 20, 30]),
        socket(AF_INET, [10, 2, 1, 40]),
        socket(AF_INET, [192, 168, 20, 30]),
        socket(AF_INET, [172, 30, 2, 1]),
        socket(AF_INET6, [192, 168, 20, 50]),
        socket(AF_INET, [255, 255, 255, 255]),
        socket(AF_INET, [127, 0, 0, 1]),
        socket(AF_INET, [10, 2, 1, 80]),
        socket(AF_INET, [10, 2, 1, 90]),
        socket(AF_INET, [10, 2, 1, 100]),
    ];
    let mut unicast = [IP_ADAPTER_UNICAST_ADDRESS_LH::default(); 10];
    let start = unicast.as_mut_ptr();
    for (i, (entry, addr)) in unicast.iter_mut().zip(&mut sockets).enumerate() {
        entry.Address.lpSockaddr = ptr::from_mut(addr).cast();
        entry.Address.iSockaddrLength = size_of::<SOCKADDR_IN>() as i32;
        entry.DadState = IpDadStatePreferred;
        if i < 8 { entry.Next = start.wrapping_add(i + 1); }
    }
    unicast[3].DadState = IpDadStateTentative;
    unicast[6].DadState = IpDadStateDeprecated;
    unicast[7].Address.iSockaddrLength = 0;
    unicast[8].Address.lpSockaddr = ptr::null_mut();
    let start = unicast.as_mut_ptr();
    let mut down = IP_ADAPTER_ADDRESSES_LH { FirstUnicastAddress: start.wrapping_add(9), ..Default::default() };
    let ips = enumerate(|head, _| {
        let up = IP_ADAPTER_ADDRESSES_LH { OperStatus: IfOperStatusUp, FirstUnicastAddress: start, Next: ptr::from_mut(&mut down), ..Default::default() };
        // 枚举替身在系统提供的存储中放入头节点；其余夹具仍存活。
        unsafe { head.write(up) };
        NO_ERROR
    })
    .unwrap();
    assert_eq!(ips, ["10.2.1.40", "127.0.0.1", "192.168.20.30"]);
}

fn socket(family: u16, octets: [u8; 4]) -> SOCKADDR_IN {
    let mut addr = SOCKADDR_IN { sin_family: family, ..Default::default() };
    addr.sin_addr.S_un.S_addr = u32::from_ne_bytes(octets);
    addr
}
