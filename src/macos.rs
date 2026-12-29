use super::*;
unsafe extern "C" {
    fn hub_change() -> i64;
    fn hub_read(revision: i64, mask: u8, data: *mut u8, limit: usize, length: *mut usize) -> i32;
    fn hub_write(kind: i32, data: *const u8, length: usize) -> i64;
}
pub(super) async fn desktop(local: Publisher, mut remote: Changes, send: u8) -> Result<()> {
    // Ignore existing clipboard data and our own remote writes.
    let mut revision = unsafe { hub_change() };
    let mut buffer = Vec::new();
    loop {
        tokio::select! {
            result=remote.changed()=>{
                result?;
                if let Some(clip)=remote.borrow_and_update().as_ref(){
                    // SAFETY: hub_write copies the slice before returning.
                    revision=unsafe{hub_write(clip.kind.into(),clip.data.as_ptr(),clip.data.len())};
                    ensure!(revision>=0,"无法写入剪贴板");
                }
            }
            _=sleep(Duration::from_millis(300)), if send!=0=>{
                let current=unsafe{hub_change()};
                if current==revision{continue}
                revision=current;
                buffer.resize(LIMIT,0);
                let mut n=0;
                // SAFETY: hub_read enforces limit and retains no pointers.
                let kind=unsafe{hub_read(current,send,buffer.as_mut_ptr(),buffer.len(),&mut n)};
                if kind>0 && let Ok(clip)=Clip::new(kind as u8,buffer[..n].to_vec()){
                    local.send_replace(Some(clip));
                }
            }
        }
    }
}
