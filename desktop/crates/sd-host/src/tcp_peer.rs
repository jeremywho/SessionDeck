//! Who is on the other end of a loopback connection (`Host/TcpPeer.cs`), and the process table to
//! walk from there.

#![cfg(windows)]

use std::collections::HashMap;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL};
use windows::Win32::Networking::WinSock::AF_INET;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use crate::child_job::{owned, raw};

const LOOPBACK: u32 = 0x0100_007F;
const ROW_WORDS: usize = 6;
const ROW_LOCAL_ADDR: usize = 1;
const ROW_LOCAL_PORT: usize = 2;
const ROW_OWNING_PID: usize = 5;

/// The pid owning the loopback socket whose local port is `port`, or 0 when none is found.
/// Looked up while the request is still being served, so the socket is open.
pub fn owning_pid(port: u16) -> u32 {
    let Some(table) = tcp_table() else { return 0 };
    let count = table.first().copied().unwrap_or(0) as usize;
    table[1..]
        .chunks_exact(ROW_WORDS)
        .take(count)
        .find(|row| {
            u16::from_be(row[ROW_LOCAL_PORT] as u16) == port && row[ROW_LOCAL_ADDR] == LOOPBACK
        })
        .map_or(0, |row| row[ROW_OWNING_PID])
}

fn tcp_table() -> Option<Vec<u32>> {
    let mut size = 0u32;
    for _ in 0..4 {
        let mut buf = vec![0u32; (size as usize).div_ceil(4).max(1)];
        let rc = unsafe {
            GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if rc == ERROR_INSUFFICIENT_BUFFER.0 {
            continue;
        }
        return (rc == NO_ERROR.0).then_some(buf);
    }
    None
}

/// Every process now running: pid to (parent pid, exe name).
pub fn build_process_table() -> HashMap<u32, (u32, String)> {
    let mut table = HashMap::new();
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return table;
    };
    let snapshot = owned(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Process32FirstW(raw(&snapshot), &mut entry) }.is_ok();
    while more {
        let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
        table.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
        more = unsafe { Process32NextW(raw(&snapshot), &mut entry) }.is_ok();
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    #[test]
    fn the_tcp_table_names_the_process_behind_a_loopback_connection() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, peer) = listener.accept().unwrap();
        assert_eq!(peer.port(), client.local_addr().unwrap().port());
        assert_eq!(owning_pid(peer.port()), std::process::id());
        assert_eq!(owning_pid(listener.local_addr().unwrap().port()), std::process::id());
        assert_eq!(owning_pid(1), 0);
        drop((accepted, client));
    }

    #[test]
    fn the_process_table_holds_this_process_and_its_parent() {
        let table = build_process_table();
        let (parent, name) = table.get(&std::process::id()).expect("this process");
        assert!(name.to_ascii_lowercase().ends_with(".exe"), "{name}");
        assert!(*parent > 0);
    }
}
