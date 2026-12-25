#![windows_subsystem = "windows"]

mod uia;
mod update;


use std::{collections::{HashMap,HashSet}, ffi::{c_char,c_void,CStr}, fs::{self,File}, io::{BufRead,BufReader,Read,Seek,SeekFrom,Write}, os::windows::process::CommandExt, path::{Path,PathBuf}, process::Command, ptr::null_mut, sync::{atomic::{AtomicBool,Ordering},Arc,Mutex,OnceLock}, thread};
use windows_sys::Win32::{
    Foundation::*, Graphics::Gdi::*, Storage::FileSystem::{MoveFileExW,ReplaceFileW,MOVEFILE_REPLACE_EXISTING,MOVEFILE_WRITE_THROUGH,REPLACEFILE_WRITE_THROUGH}, System::{LibraryLoader::{GetModuleHandleW,GetModuleFileNameW,GetProcAddress,LoadLibraryW},Registry::{RegDeleteKeyValueW,RegGetValueW,RegSetKeyValueW,HKEY_CURRENT_USER,REG_SZ,RRF_RT_REG_SZ},Threading::{OpenProcess,WaitForSingleObject,PROCESS_QUERY_LIMITED_INFORMATION,PROCESS_SYNCHRONIZE}},
    UI::{Controls::{DRAWITEMSTRUCT,ODS_DISABLED,ODS_FOCUS},HiDpi::GetDpiForWindow,Input::KeyboardAndMouse::EnableWindow,Shell::{Shell_NotifyIconW,NOTIFYICONDATAW,NIF_ICON,NIF_MESSAGE,NIF_TIP,NIM_ADD,NIM_DELETE},WindowsAndMessaging::*},
};

const WM_APP_REFRESH: u32 = WM_APP + 1;
const WM_APP_PLACE: u32 = WM_APP + 2;
const WM_APP_TRAY: u32 = WM_APP + 3;
const WM_APP_UPDATE: u32 = WM_APP + 4;
const TIMER_REFRESH: usize = 1;
const TRAY_ID: u32 = 1;
const CMD_SETTINGS: usize = 2001;
const CMD_EXIT: usize = 2002;
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "CodexContextHub";

#[derive(Default, Clone)]
struct UsageSnapshot {
    turns: u64,
    steps: u64,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
}

impl UsageSnapshot {
    fn total_tokens(&self)->u64 { self.input_tokens.saturating_add(self.output_tokens) }
}

#[derive(Clone)]
struct View {
    usage: UsageSnapshot,
    balance: String,
}

impl Default for View {
    fn default()->Self { Self { usage: UsageSnapshot::default(), balance: "余额 —".into() } }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Appearance { background:u32, foreground:u32 }

impl Default for Appearance {
    fn default()->Self { Self { background:rgb(255,255,255), foreground:rgb(102,102,107) } }
}

struct App {
    view: Arc<Mutex<View>>,
    placement: Arc<Mutex<uia::Placement>>,
    last_usage_fetch: Mutex<Option<std::time::Instant>>,
    last_balance_fetch: Mutex<Option<std::time::Instant>>,
    settings_hwnd: Mutex<isize>,
    appearance: Mutex<Appearance>,
    update_state: Arc<Mutex<update::UpdateState>>,
    update_hwnd: Mutex<isize>,
    update_cancel: Arc<AtomicBool>,
}
const USAGE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
const BALANCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Default)]
struct ProviderToml {
    base_url: String,
    bearer_token: String,
    env_key: String,
}

#[derive(Default)]
struct CodexConfig {
    model: String,
    provider: String,
    providers: HashMap<String, ProviderToml>,
}

fn unquote_toml_name(value: &str) -> String {
    let value=value.trim();
    if value.len()>=2 && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\''))) {
        return value[1..value.len()-1].to_string();
    }
    value.to_string()
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let raw=raw.trim();
    if raw.starts_with('\'') {
        return raw[1..].find('\'').map(|end| raw[1..1+end].to_string());
    }
    if !raw.starts_with('"') { return None; }
    let mut out=String::new();
    let mut escaped=false;
    for ch in raw[1..].chars() {
        if escaped { out.push(match ch { 'n'=>'\n', 'r'=>'\r', 't'=>'\t', other=>other }); escaped=false; }
        else if ch=='\\' { escaped=true; }
        else if ch=='"' { return Some(out); }
        else { out.push(ch); }
    }
    None
}

fn parse_codex_config(text: &str) -> CodexConfig {
    let mut result=CodexConfig::default();
    let mut section=String::new();
    for raw in text.lines() {
        let line=raw.trim();
        if line.is_empty() || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            section=line[1..line.len()-1].trim().to_string();
            continue;
        }
        let Some((key,value_raw))=line.split_once('=') else { continue };
        let key=key.trim();
        let Some(value)=parse_toml_string(value_raw) else { continue };
        if section.is_empty() {
            if key=="model" { result.model=value; }
            else if key=="model_provider" { result.provider=value; }
            continue;
        }
        let Some(provider_key)=section.strip_prefix("model_providers.") else { continue };
        let provider=result.providers.entry(unquote_toml_name(provider_key)).or_default();
        match key {
            "base_url" => provider.base_url=value,
            "experimental_bearer_token" => provider.bearer_token=value,
            "env_key" => provider.env_key=value,
            _ => {}
        }
    }
    result
}

fn read_codex_config() -> CodexConfig {
    let text=fs::read_to_string(codex_home().join("config.toml")).unwrap_or_default();
    parse_codex_config(&text)
}

fn credential_from_config(config: &CodexConfig) -> Option<String> {
    let provider=config.providers.get(&config.provider).or_else(|| {
        config.providers.iter().find(|(name,p)| name.to_lowercase().contains("deepseek") || p.base_url.to_lowercase().contains("api.deepseek.com")).map(|(_,p)| p)
    })?;
    let is_deepseek=config.provider.to_lowercase().contains("deepseek")
        || provider.base_url.to_lowercase().contains("api.deepseek.com");
    if !is_deepseek { return None; }
    let token=if !provider.bearer_token.is_empty() { provider.bearer_token.clone() }
        else if !provider.env_key.is_empty() { std::env::var(&provider.env_key).unwrap_or_default() }
        else { String::new() };
    let token=token.trim();
    if token.is_empty() || token.contains('\r') || token.contains('\n') { None } else { Some(token.to_string()) }
}

fn deepseek_credential() -> Option<String> {
    credential_from_config(&read_codex_config())
}

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
fn rgb(r:u8,g:u8,b:u8)->u32 {(r as u32)|((g as u32)<<8)|((b as u32)<<16)}

fn app_icon()->HICON { unsafe { LoadIconW(GetModuleHandleW(null_mut()),1usize as *const u16) } }

fn dominant_color(samples:&[u32])->Option<u32> {
    let mut counts:HashMap<u32,usize>=HashMap::new();
    for color in samples.iter().copied().filter(|color|*color!=0xffff_ffff) { *counts.entry(color).or_default()+=1; }
    counts.into_iter().max_by_key(|(_,count)|*count).map(|(color,_)|color)
}

fn foreground_for(background:u32)->u32 {
    let r=(background&0xff) as f64; let g=((background>>8)&0xff) as f64; let b=((background>>16)&0xff) as f64;
    if 0.299*r+0.587*g+0.114*b<128.0 { rgb(220,220,220) } else { rgb(102,102,107) }
}

fn sample_background(points:&[(i32,i32)])->Option<u32> {
    if points.is_empty(){return None;}
    unsafe {
        let hdc=GetDC(null_mut()); if hdc.is_null(){return None;}
        let colors=points.iter().map(|(x,y)|GetPixel(hdc,*x,*y)).collect::<Vec<_>>(); ReleaseDC(null_mut(),hdc);
        dominant_color(&colors)
    }
}

fn refresh_appearance(app:&App,placement:&uia::Placement)->bool {
    if !placement.visible { return false; }
    let Some(background)=sample_background(&placement.background_points) else { return false; };
    let next=Appearance{background,foreground:foreground_for(background)}; let mut current=app.appearance.lock().unwrap();
    if *current==next { false } else { *current=next; true }
}

fn copy_tooltip(dst:&mut [u16],text:&str) {
    let values:Vec<u16>=text.encode_utf16().take(dst.len().saturating_sub(1)).collect();
    dst[..values.len()].copy_from_slice(&values);
    if !dst.is_empty() { dst[values.len()]=0; }
}

fn current_executable()->String {
    let mut buffer=[0u16;32768];
    let len=unsafe { GetModuleFileNameW(null_mut(),buffer.as_mut_ptr(),buffer.len() as u32) } as usize;
    String::from_utf16_lossy(&buffer[..len.min(buffer.len())])
}

fn startup_command(path:&str)->String { format!("\"{}\"",path) }

fn startup_registered()->bool {
    let key=wide(RUN_KEY); let value=wide(RUN_VALUE); let mut data=[0u16;4096]; let mut bytes=(data.len()*2) as u32;
    let ok=unsafe { RegGetValueW(HKEY_CURRENT_USER,key.as_ptr(),value.as_ptr(),RRF_RT_REG_SZ,null_mut(),data.as_mut_ptr() as *mut c_void,&mut bytes)==0 };
    if !ok { return false; }
    let chars=(bytes as usize/2).min(data.len());
    let stored=String::from_utf16_lossy(&data[..chars]); let stored=stored.trim_end_matches('\0');
    stored.eq_ignore_ascii_case(&startup_command(&current_executable()))
}

fn apply_startup(enabled:bool)->bool {
    let key=wide(RUN_KEY); let value=wide(RUN_VALUE);
    unsafe {
        if enabled {
            let command=wide(&startup_command(&current_executable()));
            RegSetKeyValueW(HKEY_CURRENT_USER,key.as_ptr(),value.as_ptr(),REG_SZ,command.as_ptr() as *const c_void,(command.len()*2) as u32)==0
        } else {
            let result=RegDeleteKeyValueW(HKEY_CURRENT_USER,key.as_ptr(),value.as_ptr());
            result==0 || result==ERROR_FILE_NOT_FOUND
        }
    }
}

fn persist_startup_setting(enabled:bool,persist:impl FnOnce(bool)->bool,show_error:impl FnOnce())->bool {
    if persist(enabled) { true } else { show_error(); false }
}

fn startup_toggle_checked(button:HWND)->bool {
    unsafe { GetWindowLongPtrW(button,GWLP_USERDATA)!=0 }
}

fn set_startup_toggle_checked(button:HWND,checked:bool) {
    unsafe {
        SetWindowLongPtrW(button,GWLP_USERDATA,checked as isize);
        InvalidateRect(button,null_mut(),0);
    }
}

fn tray_data(hwnd:HWND)->NOTIFYICONDATAW {
    let mut data:NOTIFYICONDATAW=unsafe{std::mem::zeroed()};
    data.cbSize=std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd=hwnd; data.uID=TRAY_ID; data.uFlags=NIF_MESSAGE|NIF_ICON|NIF_TIP; data.uCallbackMessage=WM_APP_TRAY;
    data.hIcon=app_icon();
    copy_tooltip(&mut data.szTip,"Codex Context Hub");
    data
}

fn add_tray_icon(hwnd:HWND) { let data=tray_data(hwnd); unsafe { let _=Shell_NotifyIconW(NIM_ADD,&data); } }
fn remove_tray_icon(hwnd:HWND) { let data=tray_data(hwnd); unsafe { let _=Shell_NotifyIconW(NIM_DELETE,&data); } }

fn show_tray_menu(hwnd:HWND) {
    unsafe {
        let menu=CreatePopupMenu();
        if menu.is_null() { return; }
        let settings=wide("设置…"); let exit=wide("退出");
        AppendMenuW(menu,MF_STRING,CMD_SETTINGS,settings.as_ptr());
        AppendMenuW(menu,MF_SEPARATOR,0,null_mut());
        AppendMenuW(menu,MF_STRING,CMD_EXIT,exit.as_ptr());
        let mut point:POINT=std::mem::zeroed(); GetCursorPos(&mut point);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(menu,TPM_RIGHTBUTTON|TPM_BOTTOMALIGN,point.x,point.y,0,hwnd,null_mut());
        PostMessageW(hwnd,WM_NULL,0,0);
        DestroyMenu(menu);
    }
}

const CHECK_STARTUP_ID:i32=3001;
const SAVE_SETTINGS_ID:i32=3002;
const CANCEL_SETTINGS_ID:i32=3003;
const VERSION_BUTTON_ID:i32=3004;
const UPDATE_PRIMARY_ID:i32=4101;
const UPDATE_CLOSE_ID:i32=4102;
const UPDATE_NOTES_ID:i32=4103;

#[derive(Clone,Copy)]
struct UiPalette { bg:u32, card:u32, border:u32, text:u32, muted:u32, primary_bg:u32, primary_fg:u32, secondary_bg:u32, secondary_fg:u32, accent:u32 }

fn current_version()->&'static str { env!("CARGO_PKG_VERSION") }

fn appearance_is_dark(appearance:Appearance)->bool {
    let r=(appearance.background&0xff) as f64; let g=((appearance.background>>8)&0xff) as f64; let b=((appearance.background>>16)&0xff) as f64;
    0.299*r+0.587*g+0.114*b<128.0
}

fn ui_palette(appearance:Appearance)->UiPalette {
    if appearance_is_dark(appearance) {
        UiPalette{bg:rgb(24,24,24),card:appearance.background,border:rgb(76,76,76),text:rgb(238,238,238),muted:rgb(168,168,168),primary_bg:rgb(238,238,238),primary_fg:rgb(24,24,24),secondary_bg:rgb(66,66,66),secondary_fg:rgb(238,238,238),accent:rgb(76,141,255)}
    } else {
        UiPalette{bg:rgb(246,247,249),card:rgb(255,255,255),border:rgb(225,228,232),text:rgb(24,24,24),muted:rgb(108,112,118),primary_bg:rgb(24,24,24),primary_fg:rgb(255,255,255),secondary_bg:rgb(255,255,255),secondary_fg:rgb(32,32,32),accent:rgb(45,105,230)}
    }
}

unsafe fn ui_font(scale:f64,pixels:f64,weight:i32)->HFONT {
    let face=wide("Segoe UI");
    CreateFontW(-((pixels*scale).round() as i32),0,0,0,weight,0,0,0,DEFAULT_CHARSET as u32,OUT_DEFAULT_PRECIS as u32,CLIP_DEFAULT_PRECIS as u32,CLEARTYPE_QUALITY as u32,(DEFAULT_PITCH|FF_DONTCARE) as u32,face.as_ptr())
}

unsafe fn fill_rect_color(hdc:HDC,rect:&RECT,color:u32) {
    let brush=CreateSolidBrush(color); FillRect(hdc,rect,brush); DeleteObject(brush as HGDIOBJ);
}

unsafe fn rounded_rect(hdc:HDC,rect:&RECT,radius:i32,fill:u32,border:u32) {
    let brush=CreateSolidBrush(fill); let pen=CreatePen(PS_SOLID,1,border); let old_brush=SelectObject(hdc,brush); let old_pen=SelectObject(hdc,pen);
    RoundRect(hdc,rect.left,rect.top,rect.right,rect.bottom,radius*2,radius*2);
    SelectObject(hdc,old_brush); SelectObject(hdc,old_pen); DeleteObject(brush as HGDIOBJ); DeleteObject(pen as HGDIOBJ);
}

unsafe fn draw_text_color(hdc:HDC,text:&str,rect:&mut RECT,color:u32,flags:u32,font:HFONT) {
    let old=SelectObject(hdc,font); SetBkMode(hdc,1); SetTextColor(hdc,color); let text=wide(text); DrawTextW(hdc,text.as_ptr(),-1,rect,flags); SelectObject(hdc,old);
}

fn create_settings_control(parent:HWND,class:&str,text:&str,style:u32,id:i32,x:i32,y:i32,w:i32,h:i32) {
    unsafe {
        let class=wide(class); let text=wide(text); let instance=GetModuleHandleW(null_mut());
        CreateWindowExW(0,class.as_ptr(),text.as_ptr(),WS_CHILD|WS_VISIBLE|style,x,y,w,h,parent,id as usize as *mut c_void,instance,null_mut());
    }
}

fn request_update_check(state:Arc<Mutex<update::UpdateState>>,main_hwnd:isize) {
    {
        let mut current=state.lock().unwrap();
        if current.is_busy(){return;}
        *current=update::UpdateState::Checking;
    }
    unsafe { PostMessageW(main_hwnd as HWND,WM_APP_UPDATE,0,0); }
    thread::spawn(move||{
        let result=update::check_latest(current_version());
        *state.lock().unwrap()=result;
        unsafe { PostMessageW(main_hwnd as HWND,WM_APP_UPDATE,0,0); }
    });
}

#[repr(C)]
struct CharFormatW { size:u32, mask:u32, effects:u32, height:i32, offset:i32, color:u32, charset:u8, pitch:u8, face:[u16;32] }

fn update_window_state(app:&App)->update::UpdateState { app.update_state.lock().unwrap().clone() }

fn refresh_update_window(hwnd:HWND,app:&App) {
    unsafe {
        let state=update_window_state(app); let palette=ui_palette(*app.appearance.lock().unwrap());
        let notes=GetDlgItem(hwnd,UPDATE_NOTES_ID); if !notes.is_null() {
            let text=match &state {
                update::UpdateState::Available(release)=>Some(update::format_release_notes(&release.notes)),
                update::UpdateState::UpToDate{current,latest}=>Some(format!("当前版本：v{}\r\nGitHub 最新版本：v{}\r\n\r\n已是最新版本。",current,latest)),
                update::UpdateState::Failed{message,release:Some(release)}=>Some(format!("{}\r\n\r\n{}",message,update::format_release_notes(&release.notes))),
                update::UpdateState::Failed{message,release:None}=>Some(message.clone()),
                update::UpdateState::Checking|update::UpdateState::Idle=>Some("正在检查 GitHub 最新版本…".into()),
                update::UpdateState::Downloading{..}|update::UpdateState::Verifying{..}|update::UpdateState::Ready{..}=>None,
            };
            if let Some(text)=text { let text=wide(&text); SetWindowTextW(notes,text.as_ptr()); }
            SendMessageW(notes,0x0443,0,palette.card as isize);
            let mut format=CharFormatW{size:std::mem::size_of::<CharFormatW>() as u32,mask:0x40000000,effects:0,height:0,offset:0,color:palette.text,charset:0,pitch:0,face:[0;32]};
            SendMessageW(notes,0x0444,4,&mut format as *mut CharFormatW as isize);
        }
        let primary=GetDlgItem(hwnd,UPDATE_PRIMARY_ID);
        if !primary.is_null() {
            let (label,enabled)=match &state {
                update::UpdateState::Available(release) if release.installable()=>(format!("更新到 v{}",release.version),true),
                update::UpdateState::Available(_)=>("无法自动更新".into(),false),
                update::UpdateState::Failed{release:Some(release),..} if release.installable()=>(format!("重试更新 v{}",release.version),true),
                update::UpdateState::Failed{release:None,..}=>("重试检查".into(),true),
                update::UpdateState::Downloading{percent,..}=>(format!("下载中 {}%",percent),false),
                update::UpdateState::Verifying{..}=>("正在校验…".into(),false),
                update::UpdateState::Ready{..}=>("正在重启…".into(),false),
                _=>("检查更新".into(),false),
            };
            let text=wide(&label); SetWindowTextW(primary,text.as_ptr()); EnableWindow(primary,if enabled{1}else{0});
        }
        InvalidateRect(hwnd,null_mut(),1);
    }
}

unsafe extern "system" fn update_proc(hwnd:HWND,msg:u32,wp:WPARAM,lp:LPARAM)->LRESULT {
    if msg==WM_NCCREATE { let create=&*(lp as *const CREATESTRUCTW); SetWindowLongPtrW(hwnd,GWLP_USERDATA,create.lpCreateParams as isize); }
    let app_ptr=GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App;
    if !app_ptr.is_null() {
        let app=&*app_ptr;
        match msg {
            WM_CREATE => {
                let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0); let s=|v:f64|(v*scale).round() as i32; let instance=GetModuleHandleW(null_mut());
                let library=wide("Msftedit.dll"); let note_module=LoadLibraryW(library.as_ptr());
                let notes_class=if note_module.is_null(){wide("EDIT")}else{wide("RICHEDIT50W")}; let notes_text=wide("");
                let notes_style=WS_CHILD|WS_VISIBLE|WS_VSCROLL|ES_MULTILINE as u32|ES_READONLY as u32|ES_AUTOVSCROLL as u32|ES_NOHIDESEL as u32;
                let notes=CreateWindowExW(0,notes_class.as_ptr(),notes_text.as_ptr(),notes_style,s(22.0),s(86.0),s(516.0),s(292.0),hwnd,UPDATE_NOTES_ID as usize as *mut c_void,instance,null_mut());
                SendMessageW(notes,WM_SETFONT,GetStockObject(DEFAULT_GUI_FONT) as usize,1);
                create_settings_control(hwnd,"BUTTON","检查更新",BS_OWNERDRAW as u32|WS_TABSTOP,UPDATE_PRIMARY_ID,s(336.0),s(452.0),s(112.0),s(36.0));
                create_settings_control(hwnd,"BUTTON","关闭",BS_OWNERDRAW as u32|WS_TABSTOP,UPDATE_CLOSE_ID,s(458.0),s(452.0),s(80.0),s(36.0));
                refresh_update_window(hwnd,app); 0
            }
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps:PAINTSTRUCT=std::mem::zeroed(); let hdc=BeginPaint(hwnd,&mut ps); let mut rc:RECT=std::mem::zeroed(); GetClientRect(hwnd,&mut rc); let palette=ui_palette(*app.appearance.lock().unwrap()); let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0);
                fill_rect_color(hdc,&rc,palette.bg); let state=update_window_state(app);
                let (title,status)=match &state {
                    update::UpdateState::Available(release)=>(format!("发现新版本 v{}",release.version),format!("当前 v{}  ·  最新 v{}",current_version(),release.version)),
                    update::UpdateState::UpToDate{..}=>("已是最新版本".into(),format!("当前版本 v{}",current_version())),
                    update::UpdateState::Failed{message,release:Some(release)}=>(format!("更新到 v{}",release.version),message.clone()),
                    update::UpdateState::Failed{message,release:None}=>("检查更新失败".into(),message.clone()),
                    update::UpdateState::Downloading{percent,..}=>("正在下载更新".into(),format!("下载进度 {}%",percent)),
                    update::UpdateState::Verifying{..}=>("正在校验更新".into(),"正在验证 SHA-256 与文件大小".into()),
                    update::UpdateState::Ready{version}=>("准备重启更新".into(),format!("v{} 已准备完成",version)),
                    _=>("检查更新".into(),"正在查询 GitHub 最新正式版本".into()),
                };
                let title_font=ui_font(scale,20.0,600); let body_font=ui_font(scale,13.0,400); let mut title_rect=RECT{left:(24.0*scale) as i32,top:(22.0*scale) as i32,right:rc.right-(24.0*scale) as i32,bottom:(56.0*scale) as i32}; draw_text_color(hdc,&title,&mut title_rect,palette.text,DT_LEFT|DT_SINGLELINE|DT_VCENTER,title_font);
                let mut status_rect=RECT{left:(24.0*scale) as i32,top:(54.0*scale) as i32,right:rc.right-(24.0*scale) as i32,bottom:(80.0*scale) as i32}; draw_text_color(hdc,&status,&mut status_rect,palette.muted,DT_LEFT|DT_SINGLELINE|DT_VCENTER,body_font);
                if let update::UpdateState::Downloading{percent,..}=state { let bar=RECT{left:(24.0*scale) as i32,top:(392.0*scale) as i32,right:rc.right-(24.0*scale) as i32,bottom:(402.0*scale) as i32}; rounded_rect(hdc,&bar,(5.0*scale) as i32,palette.border,palette.border); let mut fill=bar; fill.right=fill.left+((fill.right-fill.left)*percent as i32/100); if fill.right>fill.left { rounded_rect(hdc,&fill,(5.0*scale) as i32,palette.accent,palette.accent); } }
                DeleteObject(title_font as HGDIOBJ); DeleteObject(body_font as HGDIOBJ); EndPaint(hwnd,&ps); 0
            }
            WM_DRAWITEM => {
                let draw=&*(lp as *const DRAWITEMSTRUCT); let palette=ui_palette(*app.appearance.lock().unwrap()); let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0); let primary=wp as i32==UPDATE_PRIMARY_ID; let disabled=draw.itemState&ODS_DISABLED!=0; let fill=if primary{palette.primary_bg}else{palette.secondary_bg}; let fg=if disabled{palette.muted}else if primary{palette.primary_fg}else{palette.secondary_fg};
                rounded_rect(draw.hDC,&draw.rcItem,(8.0*scale) as i32,fill,if primary{fill}else{palette.border}); let font=ui_font(scale,13.0,600); let mut rect=draw.rcItem; let label=wide(""); let _=label; let mut buffer=[0u16;64]; GetWindowTextW(draw.hwndItem,buffer.as_mut_ptr(),buffer.len() as i32); let text=String::from_utf16_lossy(&buffer[..buffer.iter().position(|c|*c==0).unwrap_or(buffer.len())]);
                draw_text_color(draw.hDC,&text,&mut rect,fg,DT_CENTER|DT_SINGLELINE|DT_VCENTER,font); DeleteObject(font as HGDIOBJ); if draw.itemState&ODS_FOCUS!=0 { DrawFocusRect(draw.hDC,&draw.rcItem); } 1
            }
            WM_COMMAND => {
                let id=(wp&0xFFFF) as i32;
                if id==UPDATE_CLOSE_ID { if matches!(update_window_state(app),update::UpdateState::Downloading{..}){app.update_cancel.store(true,Ordering::SeqCst); *app.update_state.lock().unwrap()=update::UpdateState::Failed{message:"下载已取消".into(),release:None};} DestroyWindow(hwnd); }
                else if id==UPDATE_PRIMARY_ID {
                    let state=update_window_state(app);
                    match state {
                        update::UpdateState::Available(release) if release.installable()=>start_update_download(app,release,hwnd as isize),
                        update::UpdateState::Failed{release:Some(release),..} if release.installable()=>start_update_download(app,release,hwnd as isize),
                        update::UpdateState::Failed{release:None,..}=>request_update_check(app.update_state.clone(),hwnd as isize),
                        _=>{}
                    }
                }
                0
            }
            WM_APP_UPDATE => { refresh_update_window(hwnd,app); 0 }
            WM_CLOSE => { if matches!(update_window_state(app),update::UpdateState::Downloading{..}){app.update_cancel.store(true,Ordering::SeqCst); *app.update_state.lock().unwrap()=update::UpdateState::Failed{message:"下载已取消".into(),release:None};} DestroyWindow(hwnd); 0 }
            WM_DESTROY => { if let Ok(mut current)=app.update_hwnd.lock() { *current=0; } 0 }
            _ => DefWindowProcW(hwnd,msg,wp,lp),
        }
    } else { DefWindowProcW(hwnd,msg,wp,lp) }
}

fn open_update_window(settings_hwnd:HWND) {
    unsafe {
        let app_ptr=GetWindowLongPtrW(settings_hwnd,GWLP_USERDATA) as *const App; if app_ptr.is_null(){return;} let app=&*app_ptr;
        if let Ok(current)=app.update_hwnd.lock() { if *current!=0 && IsWindow(*current as HWND)!=0 { ShowWindow(*current as HWND,SW_SHOW); SetForegroundWindow(*current as HWND); return; } }
        let instance=GetModuleHandleW(null_mut()); let class=wide("CodexContextHubUpdate"); let wc=WNDCLASSW{style:0,lpfnWndProc:Some(update_proc),cbClsExtra:0,cbWndExtra:0,hInstance:instance,hIcon:app_icon(),hCursor:LoadCursorW(null_mut(),IDC_ARROW),hbrBackground:(COLOR_WINDOW+1) as HBRUSH,lpszMenuName:null_mut(),lpszClassName:class.as_ptr()}; RegisterClassW(&wc);
        let scale=uia::dpi_scale(settings_hwnd); let title=wide("Codex Context Hub 更新"); let hwnd=CreateWindowExW(0,class.as_ptr(),title.as_ptr(),WS_OVERLAPPED|WS_CAPTION|WS_SYSMENU,CW_USEDEFAULT,CW_USEDEFAULT,(580.0*scale) as i32,(548.0*scale) as i32,settings_hwnd,null_mut(),instance,app_ptr as *mut c_void);
        if hwnd.is_null(){return;} if let Ok(mut current)=app.update_hwnd.lock(){*current=hwnd as isize;} ShowWindow(hwnd,SW_SHOW); UpdateWindow(hwnd); SetForegroundWindow(hwnd);
    }
}

unsafe extern "system" fn settings_proc(hwnd:HWND,msg:u32,wp:WPARAM,lp:LPARAM)->LRESULT {
    if msg==WM_NCCREATE {
        let create=&*(lp as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd,GWLP_USERDATA,create.lpCreateParams as isize);
    }
    match msg {
        WM_CREATE => {
            let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0);
            let s=|value:f64|(value*scale).round() as i32;
            // BS_AUTOCHECKBOX and BS_OWNERDRAW share the same button-type bits, so the control
            // must remain owner-drawn and keep its checked state explicitly.
            create_settings_control(hwnd,"BUTTON","登录 Windows 时自动启动",BS_OWNERDRAW as u32|WS_TABSTOP,CHECK_STARTUP_ID,s(28.0),s(88.0),s(384.0),s(44.0));
            create_settings_control(hwnd,"BUTTON","保存",BS_OWNERDRAW as u32|WS_TABSTOP,SAVE_SETTINGS_ID,s(232.0),s(214.0),s(88.0),s(34.0));
            create_settings_control(hwnd,"BUTTON","取消",BS_OWNERDRAW as u32|WS_TABSTOP,CANCEL_SETTINGS_ID,s(328.0),s(214.0),s(88.0),s(34.0));
            create_settings_control(hwnd,"BUTTON","",BS_OWNERDRAW as u32|WS_TABSTOP,VERSION_BUTTON_ID,s(20.0),s(214.0),s(170.0),s(34.0));
            let handle=GetDlgItem(hwnd,CHECK_STARTUP_ID); if !handle.is_null() { set_startup_toggle_checked(handle,startup_registered()); }
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps:PAINTSTRUCT=std::mem::zeroed(); let hdc=BeginPaint(hwnd,&mut ps); let mut rc:RECT=std::mem::zeroed(); GetClientRect(hwnd,&mut rc);
            let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App); let palette=ui_palette(*app.appearance.lock().unwrap()); let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0);
            fill_rect_color(hdc,&rc,palette.bg);
            let card=RECT{left:(20.0*scale) as i32,top:(18.0*scale) as i32,right:rc.right-(20.0*scale) as i32,bottom:(172.0*scale) as i32};
            rounded_rect(hdc,&card,(12.0*scale) as i32,palette.card,palette.border);
            let title_font=ui_font(scale,19.0,600); let body_font=ui_font(scale,13.0,400);
            let mut title=RECT{left:(42.0*scale) as i32,top:(36.0*scale) as i32,right:rc.right-(42.0*scale) as i32,bottom:(66.0*scale) as i32};
            draw_text_color(hdc,"Codex Context Hub",&mut title,palette.text,DT_LEFT|DT_SINGLELINE|DT_VCENTER,title_font);
            let mut subtitle=RECT{left:(42.0*scale) as i32,top:(64.0*scale) as i32,right:rc.right-(42.0*scale) as i32,bottom:(88.0*scale) as i32};
            draw_text_color(hdc,"状态条与模型选择器旁的基础状态显示。",&mut subtitle,palette.muted,DT_LEFT|DT_SINGLELINE|DT_VCENTER,body_font);
            let mut hint=RECT{left:(42.0*scale) as i32,top:(136.0*scale) as i32,right:rc.right-(42.0*scale) as i32,bottom:(162.0*scale) as i32};
            draw_text_color(hdc,"只写入当前用户的启动项，不需要管理员权限。",&mut hint,palette.muted,DT_LEFT|DT_SINGLELINE|DT_VCENTER,body_font);
            DeleteObject(title_font as HGDIOBJ); DeleteObject(body_font as HGDIOBJ); EndPaint(hwnd,&ps); 0
        }
        WM_DRAWITEM => {
            let draw=&*(lp as *const DRAWITEMSTRUCT); let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App); let palette=ui_palette(*app.appearance.lock().unwrap()); let scale=(GetDpiForWindow(hwnd) as f64/96.0).max(1.0); let id=wp as i32;
            if id==CHECK_STARTUP_ID {
                fill_rect_color(draw.hDC,&draw.rcItem,palette.card);
                let font=ui_font(scale,14.0,500); let mut label=draw.rcItem; label.left+=(12.0*scale) as i32; label.right-=(78.0*scale) as i32;
                draw_text_color(draw.hDC,"登录 Windows 时自动启动",&mut label,palette.text,DT_LEFT|DT_SINGLELINE|DT_VCENTER,font); DeleteObject(font as HGDIOBJ);
                let checked=startup_toggle_checked(draw.hwndItem); let th=(28.0*scale) as i32; let tr=RECT{left:draw.rcItem.right-(66.0*scale) as i32,top:draw.rcItem.top+(draw.rcItem.bottom-draw.rcItem.top-th)/2,right:draw.rcItem.right-(14.0*scale) as i32,bottom:0}; let tr=RECT{bottom:tr.top+th,..tr};
                rounded_rect(draw.hDC,&tr,(14.0*scale) as i32,if checked{palette.accent}else{palette.border},if checked{palette.accent}else{palette.border});
                let pad=(4.0*scale) as i32; let diameter=th-pad*2; let knob_left=if checked{tr.right-pad-diameter}else{tr.left+pad}; let knob=RECT{left:knob_left,top:tr.top+pad,right:knob_left+diameter,bottom:tr.top+pad+diameter};
                let brush=CreateSolidBrush(rgb(255,255,255)); let pen=CreatePen(PS_SOLID,1,rgb(255,255,255)); let ob=SelectObject(draw.hDC,brush); let op=SelectObject(draw.hDC,pen); Ellipse(draw.hDC,knob.left,knob.top,knob.right,knob.bottom); SelectObject(draw.hDC,ob); SelectObject(draw.hDC,op); DeleteObject(brush as HGDIOBJ); DeleteObject(pen as HGDIOBJ);
                if draw.itemState&ODS_FOCUS!=0 { DrawFocusRect(draw.hDC,&draw.rcItem); }
            } else if id==VERSION_BUTTON_ID {
                fill_rect_color(draw.hDC,&draw.rcItem,palette.bg); let font=ui_font(scale,12.0,500); let version=format!("v{}",current_version()); let mut rect=draw.rcItem; rect.left+=(8.0*scale) as i32;
                draw_text_color(draw.hDC,&version,&mut rect,palette.muted,DT_LEFT|DT_SINGLELINE|DT_VCENTER,font);
                if app.update_state.lock().unwrap().has_new() { let badge=RECT{left:draw.rcItem.left+(76.0*scale) as i32,top:draw.rcItem.top+(7.0*scale) as i32,right:draw.rcItem.left+(116.0*scale) as i32,bottom:draw.rcItem.top+(27.0*scale) as i32}; rounded_rect(draw.hDC,&badge,(10.0*scale) as i32,rgb(229,72,77),rgb(229,72,77)); let badge_font=ui_font(scale,10.0,700); let mut badge_rect=badge; draw_text_color(draw.hDC,"NEW",&mut badge_rect,rgb(255,255,255),DT_CENTER|DT_SINGLELINE|DT_VCENTER,badge_font); DeleteObject(badge_font as HGDIOBJ); }
                DeleteObject(font as HGDIOBJ); if draw.itemState&ODS_FOCUS!=0 { DrawFocusRect(draw.hDC,&draw.rcItem); }
            } else {
                let primary=id==SAVE_SETTINGS_ID; let disabled=draw.itemState&ODS_DISABLED!=0; let fill=if primary{palette.primary_bg}else{palette.secondary_bg}; let fg=if disabled{palette.muted}else if primary{palette.primary_fg}else{palette.secondary_fg};
                rounded_rect(draw.hDC,&draw.rcItem,(8.0*scale) as i32,fill,if primary{fill}else{palette.border}); let font=ui_font(scale,13.0,600); let label=if primary{"保存"}else{"取消"}; let mut rect=draw.rcItem;
                draw_text_color(draw.hDC,label,&mut rect,fg,DT_CENTER|DT_SINGLELINE|DT_VCENTER,font); DeleteObject(font as HGDIOBJ); if draw.itemState&ODS_FOCUS!=0 { DrawFocusRect(draw.hDC,&draw.rcItem); }
            }
            1
        }
        WM_COMMAND => {
            let id=(wp&0xFFFF) as i32;
            if id==SAVE_SETTINGS_ID {
                let check=GetDlgItem(hwnd,CHECK_STARTUP_ID); if !check.is_null() {
                    let enabled=startup_toggle_checked(check);
                    let saved=persist_startup_setting(enabled,apply_startup,||{
                        let message=wide("保存开机自启设置失败，请检查当前用户的启动项权限。"); let title=wide("Codex Context Hub");
                        MessageBoxW(hwnd,message.as_ptr(),title.as_ptr(),MB_OK|MB_ICONERROR);
                    });
                    if !saved {
                        return 0;
                    }
                }
                DestroyWindow(hwnd);
            } else if id==CANCEL_SETTINGS_ID { DestroyWindow(hwnd); }
            else if id==VERSION_BUTTON_ID { open_update_window(hwnd); }
            else if id==CHECK_STARTUP_ID {
                let check=GetDlgItem(hwnd,CHECK_STARTUP_ID); if !check.is_null() { set_startup_toggle_checked(check,!startup_toggle_checked(check)); }
            }
            0
        }
        WM_APP_UPDATE => {
            RedrawWindow(hwnd,null_mut(),null_mut(),RDW_INVALIDATE|RDW_ALLCHILDREN);
            let ptr=GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App; if !ptr.is_null(){let app=&*ptr; if let Ok(update)=app.update_hwnd.lock(){if *update!=0 && IsWindow(*update as HWND)!=0{PostMessageW(*update as HWND,WM_APP_UPDATE,0,0);}}}
            0
        }
        WM_CLOSE => { DestroyWindow(hwnd); 0 }
        WM_DESTROY => {
            let ptr=GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App;
            if !ptr.is_null() { let app=&*ptr; if let Ok(update)=app.update_hwnd.lock(){if *update!=0 && IsWindow(*update as HWND)!=0{PostMessageW(*update as HWND,WM_CLOSE,0,0);}} if let Ok(mut current)=app.settings_hwnd.lock() { *current=0; } }
            0
        }
        _ => DefWindowProcW(hwnd,msg,wp,lp),
    }
}

fn open_settings(main_hwnd:HWND) {
    unsafe {
        let app_ptr=GetWindowLongPtrW(main_hwnd,GWLP_USERDATA) as *const App;
        if app_ptr.is_null() { return; }
        let app=&*app_ptr;
        if let Ok(current)=app.settings_hwnd.lock() {
            if *current!=0 && IsWindow(*current as HWND)!=0 {
                ShowWindow(*current as HWND,SW_SHOW); SetForegroundWindow(*current as HWND); return;
            }
        }
        let instance=GetModuleHandleW(null_mut()); let class=wide("CodexContextHubSettings");
        let wc=WNDCLASSW{style:0,lpfnWndProc:Some(settings_proc),cbClsExtra:0,cbWndExtra:0,hInstance:instance,hIcon:app_icon(),hCursor:LoadCursorW(null_mut(),IDC_ARROW),hbrBackground:(COLOR_BTNFACE+1) as HBRUSH,lpszMenuName:null_mut(),lpszClassName:class.as_ptr()};
        RegisterClassW(&wc);
        let scale=uia::dpi_scale(main_hwnd);
        let title=wide("Codex Context Hub 设置");
        let hwnd=CreateWindowExW(0,class.as_ptr(),title.as_ptr(),WS_OVERLAPPED|WS_CAPTION|WS_SYSMENU|WS_MINIMIZEBOX,CW_USEDEFAULT,CW_USEDEFAULT,(438.0*scale) as i32,(304.0*scale) as i32,null_mut(),null_mut(),instance,app_ptr as *mut c_void);
        if hwnd.is_null() { return; }
        if let Ok(mut current)=app.settings_hwnd.lock() { *current=hwnd as isize; }
        ShowWindow(hwnd,SW_SHOW); UpdateWindow(hwnd); SetForegroundWindow(hwnd);
    }
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join(".codex")
    })
}

struct Winsqlite {
    module:HMODULE, db:*mut c_void,
    close:unsafe extern "system" fn(*mut c_void)->i32,
    prepare:unsafe extern "system" fn(*mut c_void,*const c_char,i32,*mut *mut c_void,*mut *const c_char)->i32,
    step:unsafe extern "system" fn(*mut c_void)->i32,
    column_text:unsafe extern "system" fn(*mut c_void,i32)->*const u8,
    finalize:unsafe extern "system" fn(*mut c_void)->i32,
}

fn sqlite_symbol<T:Copy>(module:HMODULE,name:&[u8])->Option<T> {
    let proc=unsafe { GetProcAddress(module,name.as_ptr()) }?;
    Some(unsafe { std::mem::transmute_copy(&proc) })
}

impl Winsqlite {
    fn open(path:&Path)->Option<Self> {
        unsafe {
            let library=wide("winsqlite3.dll"); let module=LoadLibraryW(library.as_ptr());
            if module.is_null() { return None; }
            let Some(open)=sqlite_symbol::<unsafe extern "system" fn(*const c_char,*mut *mut c_void,i32,*const c_void)->i32>(module,b"sqlite3_open_v2\0") else { FreeLibrary(module); return None };
            let close=sqlite_symbol::<unsafe extern "system" fn(*mut c_void)->i32>(module,b"sqlite3_close\0");
            let prepare=sqlite_symbol::<unsafe extern "system" fn(*mut c_void,*const c_char,i32,*mut *mut c_void,*mut *const c_char)->i32>(module,b"sqlite3_prepare_v2\0");
            let step=sqlite_symbol::<unsafe extern "system" fn(*mut c_void)->i32>(module,b"sqlite3_step\0");
            let column_text=sqlite_symbol::<unsafe extern "system" fn(*mut c_void,i32)->*const u8>(module,b"sqlite3_column_text\0");
            let finalize=sqlite_symbol::<unsafe extern "system" fn(*mut c_void)->i32>(module,b"sqlite3_finalize\0");
            let (Some(close),Some(prepare),Some(step),Some(column_text),Some(finalize))=(close,prepare,step,column_text,finalize) else { FreeLibrary(module); return None };
            let uri=format!("file:{}?mode=ro",path.to_string_lossy().replace('\\',"/"));
            let uri_c=uri.bytes().chain(Some(0)).collect::<Vec<u8>>(); let mut db=null_mut();
            let result=open(uri_c.as_ptr() as *const c_char,&mut db,1|0x40,null_mut());
            if result!=0 { if !db.is_null(){close(db);} FreeLibrary(module); return None; }
            Some(Self{module,db,close,prepare,step,column_text,finalize})
        }
    }

    fn query_text(&self,sql:&str)->Option<String> {
        let sql=sql.bytes().chain(Some(0)).collect::<Vec<u8>>(); let mut statement=null_mut();
        unsafe {
            if (self.prepare)(self.db,sql.as_ptr() as *const c_char,-1,&mut statement,null_mut())!=0 { return None; }
            let result=if (self.step)(statement)==100 {
                let text=(self.column_text)(statement,0);
                if text.is_null(){None}else{CStr::from_ptr(text as *const c_char).to_str().ok().map(str::to_string)}
            } else { None };
            (self.finalize)(statement); result
        }
    }
}

impl Drop for Winsqlite {
    fn drop(&mut self) { unsafe { (self.close)(self.db); FreeLibrary(self.module); } }
}

fn parse_active_thread(owner_raw:&str,route_raw:&str)->Option<String> {
    let owner=serde_json::from_str::<serde_json::Value>(owner_raw).ok()?; let owner=owner.as_str()?;
    let route=serde_json::from_str::<serde_json::Value>(route_raw).ok()?; let route=route["route"].as_str()?;
    if owner.is_empty() || !route.starts_with("/local/") { return None; }
    let id=route.rsplit('/').next()?;
    (id.len()==36 && id.chars().all(|c|c.is_ascii_hexdigit()||c=='-')).then(||id.to_string())
}

fn active_thread_id()->Option<String> {
    let database=Winsqlite::open(&codex_home().join(".codex-global-state.sqlite"))?;
    let owner_raw=database.query_text("SELECT value FROM settings WHERE scope='global' AND key='electron-renderer-content-owner'")?;
    let owner=serde_json::from_str::<serde_json::Value>(&owner_raw).ok()?; let owner=owner.as_str()?.replace('\'',"''");
    let sql=format!("SELECT value FROM settings WHERE scope='electron-owner-atoms:{}' AND key='desktop-last-route-v1'",owner);
    let route_raw=database.query_text(&sql)?;
    parse_active_thread(&owner_raw,&route_raw)
}

fn rollout_files() -> Vec<(std::time::SystemTime,PathBuf)> {
    fn walk(dir: &Path, out: &mut Vec<(std::time::SystemTime, PathBuf)>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() { walk(&p, out); }
            else if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                if let Ok(m) = e.metadata().and_then(|m| m.modified()) { out.push((m,p)); }
            }
        }
    }
    let mut files = Vec::new(); walk(&codex_home().join("sessions"), &mut files);
    files.sort_by_key(|x| x.0);
    files
}

#[derive(Clone)]
struct RolloutMeta { modified: std::time::SystemTime, path: PathBuf, thread_id: String, parent_id: String }

fn rollout_meta(modified: std::time::SystemTime, path: PathBuf) -> RolloutMeta {
    let mut thread_id=String::new(); let mut parent_id=String::new();
    if let Ok(file)=fs::File::open(&path) {
        let mut first=String::new();
        if BufReader::new(file).read_line(&mut first).is_ok() {
            if let Ok(v)=serde_json::from_str::<serde_json::Value>(&first) {
                let payload=&v["payload"];
                thread_id=payload["id"].as_str().or_else(||payload["session_id"].as_str()).unwrap_or("").to_string();
                parent_id=payload["parent_thread_id"].as_str().unwrap_or("").to_string();
            }
        }
    }
    if thread_id.is_empty() {
        thread_id=path.file_stem().and_then(|s|s.to_str()).and_then(|s|s.rsplit('-').next()).unwrap_or("").to_string();
    }
    RolloutMeta { modified, path, thread_id, parent_id }
}

fn rollout_metas()->Vec<RolloutMeta> {
    static INDEX:OnceLock<Mutex<HashMap<PathBuf,(std::time::SystemTime,RolloutMeta)>>>=OnceLock::new();
    let mut cache=INDEX.get_or_init(||Mutex::new(HashMap::new())).lock().unwrap(); let mut result=Vec::new();
    for (modified,path) in rollout_files() {
        if let Some((known,meta))=cache.get(&path) { if *known==modified { result.push(meta.clone()); continue; } }
        let meta=rollout_meta(modified,path.clone()); cache.insert(path, (modified,meta.clone())); result.push(meta);
    }
    result
}

fn current_rollouts() -> Vec<PathBuf> {
    let metas=rollout_metas();
    let active=active_thread_id();
    let root=active.as_ref().and_then(|id|metas.iter().find(|m|m.thread_id.eq_ignore_ascii_case(id)))
        .or_else(||metas.iter().filter(|m|m.parent_id.is_empty()).max_by_key(|m|m.modified))
        .or_else(||metas.iter().max_by_key(|m|m.modified));
    let Some(root)=root else { return Vec::new() };
    let mut result=vec![root.path.clone()];
    let mut seen=HashSet::new(); seen.insert(root.thread_id.clone());
    let mut index=0usize;
    while index<result.len() {
        let parent=if index==0 {root.thread_id.clone()} else {
            metas.iter().find(|m|m.path==result[index]).map(|m|m.thread_id.clone()).unwrap_or_default()
        };
        for meta in &metas {
            if meta.parent_id==parent && seen.insert(meta.thread_id.clone()) { result.push(meta.path.clone()); }
        }
        index+=1;
    }
    result
}

fn read_model_hint() -> String {
    if let Some(path) = current_rollouts().into_iter().next() {
        if let Ok(text) = fs::read_to_string(path) {
            for line in text.lines().rev() {
                if !line.contains("\"type\":\"turn_context\"") { continue; }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                    if let Some(m) = v["payload"]["model"].as_str() { return m.to_string(); }
                }
            }
        }
    }
    read_codex_config().model
}

fn number(value: &serde_json::Value)->u64 {
    value.as_u64().or_else(||value.as_i64().map(|n|n.max(0) as u64)).or_else(||value.as_str().and_then(|s|s.parse::<u64>().ok())).unwrap_or(0)
}

fn token_usage(value: &serde_json::Value)->Option<(u64,u64,u64)> {
    if !value.get("input_tokens").is_some() || !value.get("output_tokens").is_some() { return None; }
    let input=number(&value["input_tokens"]); let cached=number(&value["cached_input_tokens"]).min(input); let output=number(&value["output_tokens"]);
    Some((input,cached,output))
}

fn is_tool_call(value: &str)->bool {
    matches!(value,"function_call"|"custom_tool_call"|"local_shell_call"|"web_search_call"|"mcp_tool_call"|"computer_use_call"|"tool_search_call")
}

#[derive(Default)]
struct RolloutCache {
    offset:u64, responses:HashSet<String>, tools:HashSet<String>, turns:HashSet<String>,
    input:u64, cached:u64, output:u64, used_record:bool,
    fallback_total:Option<(u64,u64,u64)>, fallback_last:Option<(u64,u64,u64)>,
}

impl RolloutCache {
    fn reset(&mut self) { *self=Self::default(); }

    fn update(&mut self,path:&Path) {
        let Ok(mut file)=File::open(path) else { return };
        let Ok(length)=file.metadata().map(|m|m.len()) else { return };
        if length<self.offset { self.reset(); }
        if length==self.offset { return; }
        if file.seek(SeekFrom::Start(self.offset)).is_err() { return; }
        let mut bytes=Vec::new(); if file.read_to_end(&mut bytes).is_err() { return; }
        let mut consumed=0usize;
        while let Some(end)=bytes[consumed..].iter().position(|b|*b==b'\n') {
            let line=&bytes[consumed..consumed+end]; self.apply_line(line); consumed+=end+1;
        }
        self.offset=self.offset.saturating_add(consumed as u64);
    }

    fn contains(line:&[u8],needle:&[u8])->bool { line.windows(needle.len()).any(|part|part==needle) }

    fn apply_line(&mut self,line:&[u8]) {
        if !Self::contains(line,b"token_usage_record") && !Self::contains(line,b"token_count") && !Self::contains(line,b"task_started") && !Self::contains(line,b"response_item") { return; }
        let Ok(v)=serde_json::from_slice::<serde_json::Value>(line) else { return };
        let event_type=v["type"].as_str().unwrap_or(""); let payload=&v["payload"];
        if event_type=="event_msg" {
            let sub=payload["type"].as_str().unwrap_or("");
            if sub=="task_started" {
                let id=payload["turn_id"].as_str().or_else(||payload["root_turn_id"].as_str()).unwrap_or("");
                if !id.is_empty() { self.turns.insert(id.to_string()); }
            } else if sub=="token_count" {
                self.fallback_total=token_usage(&payload["info"]["total_token_usage"]);
                self.fallback_last=token_usage(&payload["info"]["last_token_usage"]);
            }
        } else if event_type=="token_usage_record" {
            let id=payload["response_id"].as_str().unwrap_or("");
            if !id.is_empty() && !self.responses.insert(id.to_string()) { return; }
            if let Some((i,c,o))=token_usage(&payload["usage"]) { self.input=self.input.saturating_add(i); self.cached=self.cached.saturating_add(c); self.output=self.output.saturating_add(o); self.used_record=true; }
        } else if event_type=="response_item" {
            let kind=payload["type"].as_str().unwrap_or("");
            if is_tool_call(kind) {
                let id=payload["call_id"].as_str().or_else(||payload["id"].as_str()).unwrap_or(kind);
                self.tools.insert(id.to_string());
            }
        }
    }

    fn usage(&self)->(u64,u64,u64) {
        if self.used_record { (self.input,self.cached,self.output) } else { self.fallback_total.or(self.fallback_last).unwrap_or((0,0,0)) }
    }
}

fn rollout_cache()->&'static Mutex<HashMap<PathBuf,RolloutCache>> {
    static CACHE:OnceLock<Mutex<HashMap<PathBuf,RolloutCache>>>=OnceLock::new();
    CACHE.get_or_init(||Mutex::new(HashMap::new()))
}

fn read_usage() -> UsageSnapshot {
    let paths=current_rollouts(); let mut cache=rollout_cache().lock().unwrap(); let mut total=UsageSnapshot::default();
    for (index,path) in paths.iter().enumerate() {
        let entry=cache.entry(path.clone()).or_default(); entry.update(path); let (input,cached,output)=entry.usage();
        total.input_tokens=total.input_tokens.saturating_add(input); total.cached_input_tokens=total.cached_input_tokens.saturating_add(cached); total.output_tokens=total.output_tokens.saturating_add(output);
        total.steps=total.steps.saturating_add(entry.tools.len() as u64); if index==0 { total.turns=entry.turns.len() as u64; }
    }
    total
}

extern "system" {
    fn WinHttpOpen(pszAgent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> *mut c_void;
    fn WinHttpConnect(session: *mut c_void, server: *const u16, port: u16, reserved: u32) -> *mut c_void;
    fn WinHttpOpenRequest(connect: *mut c_void, verb: *const u16, object: *const u16, version: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> *mut c_void;
    fn WinHttpSetTimeouts(session: *mut c_void, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
    fn WinHttpSetOption(internet:*const c_void,option:u32,buffer:*const c_void,length:u32)->i32;
    fn WinHttpQueryHeaders(request:*mut c_void,info:u32,name:*const u16,buffer:*mut c_void,length:*mut u32,index:*mut u32)->i32;
    fn WinHttpSendRequest(request: *mut c_void, headers: *const u16, len: u32, optional: *mut c_void, optional_len: u32, total: u32, context: usize) -> i32;
    fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
    fn WinHttpReadData(request: *mut c_void, buffer: *mut c_void, len: u32, read: *mut u32) -> i32;
    fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
}

pub(crate) fn http_get(url: &str, token: Option<&str>) -> Option<String> {
    let https = url.strip_prefix("https://")?;
    let (host, path) = match https.split_once('/') { Some((h,p)) => (h, format!("/{}",p)), None => (https,"/".into()) };
    unsafe {
        let agent=wide(&format!("CodexContextHub/{}",current_version())); let w_host=wide(host); let verb=wide("GET"); let w_path=wide(&path);
        // WINHTTP_FLAG_SECURE_DEFAULTS enables the system TLS defaults. The request itself must
        // additionally carry WINHTTP_FLAG_SECURE (0x00800000) when WinHttpConnect uses port 443.
        let ses=WinHttpOpen(agent.as_ptr(),0,null_mut(),null_mut(),0x30000000); if ses.is_null(){return None}
        let _=WinHttpSetTimeouts(ses,5000,5000,10000,15000);
        let con=WinHttpConnect(ses,w_host.as_ptr(),443,0); if con.is_null(){WinHttpCloseHandle(ses);return None}
        let req=WinHttpOpenRequest(con,verb.as_ptr(),w_path.as_ptr(),null_mut(),null_mut(),null_mut(),0x00800000); if req.is_null(){WinHttpCloseHandle(con);WinHttpCloseHandle(ses);return None}
        let mut headers=String::from("Accept: application/json\r\n"); if let Some(t)=token { headers.push_str(&format!("Authorization: Bearer {}\r\n",t)); }
        let wh=wide(&headers); let hp=if headers.is_empty(){null_mut()}else{wh.as_ptr() as *mut u16};
        let ok=WinHttpSendRequest(req,hp,if headers.is_empty(){0}else{u32::MAX},null_mut(),0,0,0)!=0 && WinHttpReceiveResponse(req,null_mut())!=0;
        let mut out=Vec::new(); if ok { loop { let mut buf=[0u8;4096]; let mut n=0u32; if WinHttpReadData(req,buf.as_mut_ptr() as *mut c_void,4096,&mut n)==0 || n==0 {break} out.extend_from_slice(&buf[..n as usize]); } }
        WinHttpCloseHandle(req);WinHttpCloseHandle(con);WinHttpCloseHandle(ses); if ok {Some(String::from_utf8_lossy(&out).into_owned())} else {None}
    }
}

fn update_cache_dir()->PathBuf {
    let base=std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(||std::env::temp_dir()); base.join("CodexContextHub").join("updates")
}

fn update_error_file()->PathBuf { update_cache_dir().join("update-error.txt") }

fn consume_update_error()->Option<String> {
    let path=update_error_file(); let message=fs::read_to_string(&path).ok().map(|text|text.trim().to_string()).filter(|text|!text.is_empty()); let _=fs::remove_file(path); message
}

fn https_target(url:&str)->Result<(String,String),String> {
    let https=url.strip_prefix("https://").ok_or("更新地址不是 HTTPS")?; let (host,path)=match https.split_once('/') {Some((h,p))=>(h,format!("/{}",p)),None=>(https,"/".into())};
    let host=host.to_ascii_lowercase(); if host!="api.github.com"&&host!="github.com"&&!host.ends_with(".githubusercontent.com"){return Err("更新重定向到了非 GitHub 地址".into());} Ok((host,path))
}

fn http_download_once(url:&str,destination:&Path,total:u64,cancel:&AtomicBool,progress:&mut dyn FnMut(u64,u64))->Result<Option<String>,String> {
    let (host,path)=https_target(url)?;
    unsafe {
        let agent=wide(&format!("CodexContextHub/{}",current_version())); let w_host=wide(&host); let verb=wide("GET"); let w_path=wide(&path);
        let session=WinHttpOpen(agent.as_ptr(),0,null_mut(),null_mut(),0x30000000); if session.is_null(){return Err("无法初始化更新下载".into());}
        let _=WinHttpSetTimeouts(session,5000,10000,15000,30000); let connect=WinHttpConnect(session,w_host.as_ptr(),443,0); if connect.is_null(){WinHttpCloseHandle(session);return Err("无法连接更新服务器".into());}
        let request=WinHttpOpenRequest(connect,verb.as_ptr(),w_path.as_ptr(),null_mut(),null_mut(),null_mut(),0x00800000); if request.is_null(){WinHttpCloseHandle(connect);WinHttpCloseHandle(session);return Err("无法创建更新下载请求".into());}
        let policy:u32=0; let _=WinHttpSetOption(request as *const c_void,88,&policy as *const u32 as *const c_void,4);
        let headers=wide("Accept: application/octet-stream\r\n"); let ok=WinHttpSendRequest(request,headers.as_ptr(),u32::MAX,null_mut(),0,0,0)!=0 && WinHttpReceiveResponse(request,null_mut())!=0;
        if !ok { WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session);return Err("更新下载请求失败".into()); }
        let mut status=0u32; let mut status_len=4u32; let _=WinHttpQueryHeaders(request,19|0x20000000,null_mut(),&mut status as *mut u32 as *mut c_void,&mut status_len,null_mut());
        if matches!(status,301|302|303|307|308) { let mut buffer=[0u16;2048]; let mut length=(buffer.len()*2) as u32; let received=WinHttpQueryHeaders(request,33,null_mut(),buffer.as_mut_ptr() as *mut c_void,&mut length,null_mut())!=0; WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session); if !received{return Err("GitHub 下载重定向缺少地址".into());} let chars=((length as usize)/2).min(buffer.len()); let location=String::from_utf16_lossy(&buffer[..chars]).trim_end_matches('\0').to_string(); let resolved=if location.starts_with("https://"){location}else if location.starts_with('/') {format!("https://{host}{location}")}else{return Err("无法解析 GitHub 下载重定向".into());}; return Ok(Some(resolved)); }
        if status!=200 { WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session);return Err(match status{404=>"更新文件不存在（404）".into(),429=>"更新下载被限流（429）".into(),_=>format!("更新下载失败（HTTP {}）",status)}); }
        let mut file=File::create(destination).map_err(|_|"无法创建更新临时文件".to_string())?; let mut received=0u64;
        loop {
            if cancel.load(Ordering::Relaxed) { drop(file); let _=fs::remove_file(destination); WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session); return Err("下载已取消".into()); }
            let mut buffer=[0u8;16384]; let mut read=0u32; let success=WinHttpReadData(request,buffer.as_mut_ptr() as *mut c_void,buffer.len() as u32,&mut read)!=0;
            if !success { drop(file); let _=fs::remove_file(destination); WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session); return Err("更新下载中断".into()); }
            if read==0 { break; }
            file.write_all(&buffer[..read as usize]).map_err(|_|"写入更新临时文件失败".to_string())?; received+=read as u64; progress(received,total.max(received));
        }
        WinHttpCloseHandle(request);WinHttpCloseHandle(connect);WinHttpCloseHandle(session); Ok(None)
    }
}

fn http_download_file(url:&str,destination:&Path,total:u64,cancel:&AtomicBool,progress:&mut dyn FnMut(u64,u64))->Result<(),String> {
    let mut current=url.to_string(); for _ in 0..=5 { if let Some(next)=http_download_once(&current,destination,total,cancel,progress)?{current=next;continue;} return Ok(()); } Err("GitHub 下载重定向次数过多".into())
}

fn update_percent(received:u64,total:u64)->u8 {
    if total==0{0}else{((received.saturating_mul(100)/total).min(100)) as u8}
}

fn notify_update(hwnd:isize){unsafe{PostMessageW(hwnd as HWND,WM_APP_UPDATE,0,0);}}

fn perform_update_download(release:update::ReleaseInfo,state:Arc<Mutex<update::UpdateState>>,cancel:Arc<AtomicBool>,notify_hwnd:isize,target_exe:PathBuf)->Result<(),String> {
    let exe=release.exe.as_ref().ok_or("Release 缺少 EXE 更新附件")?; let checksum=release.checksum.as_ref().ok_or("Release 缺少 SHA-256 校验文件")?;
    if !update::valid_asset_url(&exe.api_url)||!update::valid_asset_url(&checksum.api_url){return Err("更新附件地址不属于官方仓库".into());}
    fs::create_dir_all(update_cache_dir()).map_err(|_|"无法创建更新缓存目录".to_string())?;
    let pid=std::process::id(); let part=update_cache_dir().join(format!("CodexContextHub-v{}.{}.exe.part",release.version,pid)); let final_path=update_cache_dir().join(format!("CodexContextHub-v{}.exe",release.version)); let _=fs::remove_file(&part);
    *state.lock().unwrap()=update::UpdateState::Downloading{version:release.version.clone(),received:0,total:exe.size,percent:0}; notify_update(notify_hwnd);
    http_download_file(&exe.api_url,&part,exe.size,&cancel,&mut|received,total|{let next=update::UpdateState::Downloading{version:release.version.clone(),received,total,percent:update_percent(received,total)}; let changed={let mut current=state.lock().unwrap(); let changed=*current!=next; *current=next; changed}; if changed{notify_update(notify_hwnd);}})?;
    *state.lock().unwrap()=update::UpdateState::Verifying{version:release.version.clone()}; notify_update(notify_hwnd);
    let metadata=fs::metadata(&part).map_err(|_|"下载文件不存在".to_string())?; if exe.size>0&&metadata.len()!=exe.size {return Err(format!("更新文件大小不匹配（{} / {}）",metadata.len(),exe.size));}
    let checksum_part=update_cache_dir().join(format!("checksum.{}.part",pid)); http_download_file(&checksum.api_url,&checksum_part,checksum.size,&cancel,&mut|_,_|{})?; let checksum_text=fs::read_to_string(&checksum_part).map_err(|_|"无法读取 SHA-256 校验文件".to_string())?; let _=fs::remove_file(&checksum_part); let expected=update::expected_sha256(&checksum_text,&exe.name).ok_or("校验文件中没有当前 EXE")?; let actual=update::sha256_file(&part)?;
    if actual!=expected{let _=fs::remove_file(&part);return Err("更新文件 SHA-256 校验失败".into());}
    let _=fs::remove_file(&final_path); fs::rename(&part,&final_path).map_err(|_|"无法保存已验证的更新文件".to_string())?;
    launch_update_helper(&final_path,&target_exe)
}

fn start_update_download(app:&App,release:update::ReleaseInfo,notify_hwnd:isize) {
    if !release.installable()||app.update_cancel.swap(false,Ordering::SeqCst){return;}
    let state=app.update_state.clone(); let cancel=app.update_cancel.clone(); let target=PathBuf::from(current_executable());
    thread::spawn(move||{
        match perform_update_download(release.clone(),state.clone(),cancel.clone(),notify_hwnd,target) {
            Ok(())=>{*state.lock().unwrap()=update::UpdateState::Ready{version:release.version}; notify_update(notify_hwnd); let main=main_window_handle(); if !main.is_null(){unsafe{PostMessageW(main,WM_CLOSE,0,0);}}},
            Err(message)=>{if !cancel.load(Ordering::Relaxed){*state.lock().unwrap()=update::UpdateState::Failed{message,release:Some(release)};} notify_update(notify_hwnd);}
        }
    });
}

fn launch_update_helper(staged:&Path,target:&Path)->Result<(),String> {
    let helper=std::env::temp_dir().join(format!("CodexContextHub-updater-{}.exe",std::process::id())); let current=PathBuf::from(current_executable());
    fs::copy(&current,&helper).map_err(|_|"无法复制临时更新助手".to_string())?;
    let mut command=Command::new(&helper); command.arg("--apply-update").arg(std::process::id().to_string()).arg(staged).arg(target); command.creation_flags(0x08000000);
    if command.spawn().is_err(){let _=fs::remove_file(&helper);return Err("无法启动更新助手".into());} Ok(())
}

fn main_window_handle()->HWND { let class=wide("CodexContextHub"); let title=wide("Codex Context Hub"); unsafe{FindWindowW(class.as_ptr(),title.as_ptr())} }

fn wait_for_process_exit(pid:u32,timeout_ms:u32)->bool {
    let started=std::time::Instant::now();
    loop {
        unsafe {
            let handle=OpenProcess(PROCESS_SYNCHRONIZE|PROCESS_QUERY_LIMITED_INFORMATION,0,pid);
            if !handle.is_null(){let wait=WaitForSingleObject(handle,timeout_ms);CloseHandle(handle);return wait==0;}
        }
        if started.elapsed().as_millis()>=timeout_ms as u128{return false;} thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn replace_file_atomically(staged:&Path,target:&Path)->Result<(),String> {
    let temp_name=format!(".{}.update-{}",target.file_name().and_then(|name|name.to_str()).unwrap_or("CodexContextHub.exe"),std::process::id()); let temp_target=target.with_file_name(temp_name);
    fs::copy(staged,&temp_target).map_err(|_|"无法复制新版本文件".to_string())?; let replacement=wide(&temp_target.to_string_lossy()); let replaced=wide(&target.to_string_lossy()); let ok=unsafe{if target.exists(){ReplaceFileW(replaced.as_ptr(),replacement.as_ptr(),null_mut(),REPLACEFILE_WRITE_THROUGH,null_mut(),null_mut())!=0}else{MoveFileExW(replacement.as_ptr(),replaced.as_ptr(),MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)!=0}};
    if !ok{let _=fs::remove_file(&temp_target); return Err("无法覆盖当前应用文件，可能没有写入权限或文件正在被占用".into());} let _=fs::remove_file(&temp_target); Ok(())
}

fn run_update_helper(args:&[String])->i32 {
    let Some(pid)=args.get(2).and_then(|value|value.parse::<u32>().ok()) else{return 2}; let Some(staged)=args.get(3).map(PathBuf::from) else{return 2}; let Some(target)=args.get(4).map(PathBuf::from) else{return 2};
    if !wait_for_process_exit(pid,30_000) { return 3; }
    let replaced=replace_file_atomically(&staged,&target);
    if replaced.is_ok(){let _=fs::remove_file(&staged); if let Err(error)=Command::new(&target).spawn(){let _=fs::write(update_error_file(),format!("新版本启动失败：{}",error)); return 4;} 0} else {let message=replaced.err().unwrap_or_else(||"更新失败".into()); let _=fs::write(update_error_file(),message); let _=Command::new(&target).spawn(); 1}
}

fn updater_helper_pid(name:&str)->Option<u32> {
    name.strip_prefix("CodexContextHub-updater-")?.strip_suffix(".exe")?.parse().ok()
}

fn update_part_pid(name:&str)->Option<u32> {
    let stem=name.strip_suffix(".part")?; let stem=stem.strip_suffix(".exe").unwrap_or(stem); let (label,pid)=stem.rsplit_once('.')?;
    let owned=label=="checksum"||label=="diagnostic-update"||label=="diagnostic-checksum"||label.strip_prefix("CodexContextHub-v").map(|version|!version.is_empty()).unwrap_or(false);
    if owned {pid.parse().ok()} else {None}
}

fn process_is_running(pid:u32)->bool {
    unsafe {
        let handle=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,0,pid);
        if !handle.is_null(){CloseHandle(handle);return true;}
        GetLastError()!=ERROR_INVALID_PARAMETER
    }
}

fn cleanup_residue_in(temp_dir:&Path,cache_dir:&Path,process_running:impl Fn(u32)->bool) {
    if let Ok(entries)=fs::read_dir(temp_dir) {
        for entry in entries.flatten() {
            let name=entry.file_name(); let Some(name)=name.to_str() else {continue;};
            let Some(pid)=updater_helper_pid(name) else {continue;};
            if !process_running(pid){let _=fs::remove_file(entry.path());}
        }
    }
    if let Ok(entries)=fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let name=entry.file_name(); let Some(name)=name.to_str() else {continue;};
            let Some(pid)=update_part_pid(name) else {continue;};
            if !process_running(pid){let _=fs::remove_file(entry.path());}
        }
    }
}

fn cleanup_update_residue() {
    thread::spawn(||{
        thread::sleep(std::time::Duration::from_secs(2));
        cleanup_residue_in(&std::env::temp_dir(),&update_cache_dir(),process_is_running);
    });
}

fn write_update_asset_check(path:&str) {
    let result=(||->Result<(),String>{let release=update::latest_release_info()?; let exe=release.exe.as_ref().ok_or("missing exe")?; let checksum=release.checksum.as_ref().ok_or("missing checksum")?; if !update::valid_asset_url(&exe.api_url)||!update::valid_asset_url(&checksum.api_url){return Err("invalid asset url".into());} fs::create_dir_all(update_cache_dir()).map_err(|_|"cache mkdir".to_string())?; let pid=std::process::id(); let part=update_cache_dir().join(format!("diagnostic-update.{}.exe.part",pid)); let cancel=AtomicBool::new(false); http_download_file(&exe.api_url,&part,exe.size,&cancel,&mut |_,_|{})?; let metadata=fs::metadata(&part).map_err(|_|"metadata".to_string())?; if exe.size>0&&metadata.len()!=exe.size{return Err("size mismatch".into());} let checksum_part=update_cache_dir().join(format!("diagnostic-checksum.{}.part",pid)); http_download_file(&checksum.api_url,&checksum_part,checksum.size,&cancel,&mut |_,_|{})?; let text=fs::read_to_string(&checksum_part).map_err(|_|"checksum read".to_string())?; let _=fs::remove_file(&checksum_part); let expected=update::expected_sha256(&text,&exe.name).ok_or("checksum parse")?; let actual=update::sha256_file(&part)?; let _=fs::remove_file(&part); if actual!=expected{return Err("checksum mismatch".into());} Ok(())})();
    let status=result.map(|_|"download=ok\nchecksum=ok\n".to_string()).unwrap_or_else(|message|format!("status=failed\nreason={}\n",message)); let _=fs::write(path,status);
}

fn balance_from_json(body: &str) -> Option<String> {
    let value=serde_json::from_str::<serde_json::Value>(body).ok()?;
    let info=value["balance_infos"].as_array()?.iter()
        .find(|item| item["currency"]=="CNY")
        .or_else(|| value["balance_infos"].as_array()?.first())?;
    let total=info["total_balance"].as_str().map(str::to_string)
        .or_else(|| info["total_balance"].as_f64().map(|n| format!("{:.2}",n)))?;
    let currency=info["currency"].as_str().unwrap_or("");
    let symbol=match currency { "CNY"=>"¥", "USD"=>"$", _=>"" };
    Some(if symbol.is_empty() { format!("余额 {} {}",currency,total) } else { format!("余额 {}{}",symbol,total) })
}

fn fetch_deepseek_balance() -> Result<String, &'static str> {
    let token=deepseek_credential().ok_or("credential")?;
    let body=http_get("https://api.deepseek.com/user/balance",Some(&token)).ok_or("network")?;
    balance_from_json(&body).map(Ok).unwrap_or(Err("parse"))
}

fn deepseek_balance() -> String {
    fetch_deepseek_balance().unwrap_or_else(|_|"余额 —".into())
}

fn compact_number(value:u64)->String {
    if value>=1_000_000_000 { format!("{:.1}B",value as f64/1_000_000_000.0) }
    else if value>=1_000_000 { format!("{:.1}M",value as f64/1_000_000.0) }
    else if value>=1_000 { format!("{:.1}K",value as f64/1_000.0) }
    else { value.to_string() }
}

fn view_candidates(view: &View)->[String;3] {
    let u=&view.usage;
    let cache=if u.input_tokens>0 { format!("缓存{}%",((u.cached_input_tokens as f64*100.0/u.input_tokens as f64).round()) as u64) } else { "缓存 —".into() };
    let full=format!("{}轮{}步 · {} tok · {} · {}",u.turns,u.steps,compact_number(u.total_tokens()),cache,view.balance);
    let medium=format!("{} tok · {} · {}",compact_number(u.total_tokens()),cache,view.balance);
    let minimal=format!("{} · {}",cache,view.balance);
    [full,medium,minimal]
}

fn choose_view_text(hdc:HDC,available:i32,view:&View)->String {
    let candidates=view_candidates(view);
    for candidate in &candidates {
        let text=wide(candidate); let mut measure:RECT=RECT{left:0,top:0,right:0,bottom:0};
        unsafe { DrawTextW(hdc,text.as_ptr(),-1,&mut measure,DT_CALCRECT|DT_SINGLELINE); }
        if measure.right<=available { return candidate.clone(); }
    }
    candidates[2].clone()
}

unsafe fn select_ui_font(hdc:HDC)->(HGDIOBJ,HFONT) {
    let previous=SelectObject(hdc,GetStockObject(DEFAULT_GUI_FONT));
    let mut metrics:TEXTMETRICW=std::mem::zeroed();
    GetTextMetricsW(hdc,&mut metrics);
    let height=(metrics.tmHeight as i32).max(9);
    let face=wide("Segoe UI");
    let font=CreateFontW(-height,0,0,0,FW_NORMAL as i32,0,0,0,DEFAULT_CHARSET as u32,OUT_DEFAULT_PRECIS as u32,CLIP_DEFAULT_PRECIS as u32,CLEARTYPE_QUALITY as u32,(DEFAULT_PITCH|FF_DONTCARE) as u32,face.as_ptr());
    if !font.is_null() { SelectObject(hdc,font); }
    (previous,font)
}

unsafe fn release_ui_font(hdc:HDC,previous:HGDIOBJ,font:HFONT) {
    SelectObject(hdc,previous);
    if !font.is_null() { DeleteObject(font as HGDIOBJ); }
}

unsafe fn paint_status(hdc:HDC,rc:RECT,appearance:Appearance,align_right:bool,view:&View) {
    let width=rc.right.max(1); let height=rc.bottom.max(1);
    let buffer=CreateCompatibleDC(hdc);
    let bitmap=if buffer.is_null(){null_mut()}else{CreateCompatibleBitmap(hdc,width,height)};
    let old_bitmap=if bitmap.is_null(){null_mut()}else{SelectObject(buffer,bitmap)};
    let target=if bitmap.is_null(){hdc}else{buffer};
    let background=CreateSolidBrush(appearance.background); FillRect(target,&rc,background); DeleteObject(background as HGDIOBJ);
    let (previous,font)=select_ui_font(target); SetBkMode(target,1); SetTextColor(target,appearance.foreground);
    let text=choose_view_text(target,(rc.right-rc.left-24).max(1),view); let wt=wide(&text);
    let flags=(if align_right {DT_RIGHT}else{DT_LEFT})|DT_VCENTER|DT_SINGLELINE;
    let mut r=rc; r.left+=12;r.right-=12; DrawTextW(target,wt.as_ptr(),-1,&mut r,flags); release_ui_font(target,previous,font);
    if !bitmap.is_null(){BitBlt(hdc,0,0,width,height,buffer,0,0,SRCCOPY); SelectObject(buffer,old_bitmap); DeleteObject(bitmap as HGDIOBJ);}
    if !buffer.is_null(){DeleteDC(buffer);}
}

unsafe extern "system" fn wndproc(hwnd: HWND,msg:u32,wp:WPARAM,lp:LPARAM)->LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps:PAINTSTRUCT=std::mem::zeroed(); let hdc=BeginPaint(hwnd,&mut ps);
            let mut rc:RECT=std::mem::zeroed(); GetClientRect(hwnd,&mut rc);
            let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App);
            let appearance=*app.appearance.lock().unwrap();
            let align_right=app.placement.lock().unwrap().align_right;
            let view=app.view.lock().unwrap();
            paint_status(hdc,rc,appearance,align_right,&view);
            EndPaint(hwnd,&ps); 0
        }
        WM_TIMER => { let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App);
            let placement=app.placement.lock().unwrap().clone();
            if refresh_appearance(app,&placement) { InvalidateRect(hwnd,null_mut(),0); if let Ok(settings)=app.settings_hwnd.lock() { if *settings!=0 && IsWindow(*settings as HWND)!=0 { RedrawWindow(*settings as HWND,null_mut(),null_mut(),RDW_INVALIDATE|RDW_ALLCHILDREN|RDW_UPDATENOW); } } }
            let usage_due={ let mut last=app.last_usage_fetch.lock().unwrap(); let due=last.map(|t|t.elapsed()>=USAGE_INTERVAL).unwrap_or(true); if due {*last=Some(std::time::Instant::now());} due };
            let balance_due={ let mut last=app.last_balance_fetch.lock().unwrap(); let due=last.map(|t|t.elapsed()>=BALANCE_INTERVAL).unwrap_or(true); if due {*last=Some(std::time::Instant::now());} due };
            let hwnd_value=hwnd as isize;
            if usage_due { let view=app.view.clone(); thread::spawn(move||{let usage=read_usage(); view.lock().unwrap().usage=usage; PostMessageW(hwnd_value as HWND,WM_APP_REFRESH,0,0);}); }
            if balance_due { let view=app.view.clone(); thread::spawn(move||{let balance=deepseek_balance(); view.lock().unwrap().balance=balance; PostMessageW(hwnd_value as HWND,WM_APP_REFRESH,0,0);}); }
            0 }
        WM_APP_REFRESH => { InvalidateRect(hwnd,null_mut(),0); 0 }
        WM_APP_PLACE => { let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App); let p=app.placement.lock().unwrap().clone(); if p.visible { refresh_appearance(app,&p); SetWindowPos(hwnd,HWND_TOPMOST,p.x,p.y,p.width,p.height,SWP_NOACTIVATE|SWP_SHOWWINDOW); InvalidateRect(hwnd,null_mut(),0); } else { ShowWindow(hwnd,SW_HIDE); } 0 }
        WM_APP_UPDATE => { let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App); if let Ok(settings)=app.settings_hwnd.lock(){if *settings!=0 && IsWindow(*settings as HWND)!=0{PostMessageW(*settings as HWND,WM_APP_UPDATE,0,0);}} 0 }
        WM_APP_TRAY => {
            match lp as u32 {
                WM_LBUTTONUP|WM_LBUTTONDBLCLK => open_settings(hwnd),
                WM_RBUTTONUP|WM_CONTEXTMENU => show_tray_menu(hwnd),
                _=>{}
            }
            0
        }
        WM_COMMAND => {
            match (wp&0xFFFF) as usize {
                CMD_SETTINGS=>open_settings(hwnd),
                CMD_EXIT=>{ DestroyWindow(hwnd); },
                _=>{}
            }
            0
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            let app=&*(GetWindowLongPtrW(hwnd,GWLP_USERDATA) as *const App);
            if let Ok(current)=app.settings_hwnd.lock() { if *current!=0 && IsWindow(*current as HWND)!=0 { PostMessageW(*current as HWND,WM_CLOSE,0,0); } }
            PostQuitMessage(0); 0
        }
        _ => DefWindowProcW(hwnd,msg,wp,lp),
    }
}

fn write_balance_check(path: &str) {
    let result=match fetch_deepseek_balance() { Ok(_)=>"status=ok\n", Err("credential")=>"status=credential-unavailable\n", Err("network")=>"status=network-failed\n", _=>"status=response-invalid\n" };
    let _=fs::write(path,format!("balance-check={}\n",result.trim()));
}

fn write_usage_check(path: &str) {
    let u=read_usage();
    let _=fs::write(path,format!("turns={}\nsteps={}\ntotal_tokens={}\ninput_tokens={}\ncached_input_tokens={}\noutput_tokens={}\n",u.turns,u.steps,u.total_tokens(),u.input_tokens,u.cached_input_tokens,u.output_tokens));
}

fn write_active_thread_check(path:&str) {
    let active=active_thread_id(); let rollouts=current_rollouts();
    let found=active.as_ref().map(|id|rollouts.first().and_then(|p|p.file_stem()).and_then(|s|s.to_str()).map(|s|s.ends_with(id)).unwrap_or(false)).unwrap_or(false);
    let _=fs::write(path,format!("active_route={}\nroot_found={}\n",if active.is_some(){"yes"}else{"no"},if found{"yes"}else{"no"}));
}

fn write_layout_check(path: &str) {
    let view=View{usage:read_usage(),balance:"余额 ¥9999.99".into()};
    unsafe {
        let hdc=GetDC(null_mut());
        if hdc.is_null() { let _=fs::write(path,"layout=unavailable\n"); return; }
        let (previous,font)=select_ui_font(hdc);
        let scale=GetDeviceCaps(hdc,LOGPIXELSX as i32) as f64/96.0;
        let available=((uia::MAX_WIDTH_DIP*scale).round() as i32-24).max(1);
        let candidates=view_candidates(&view); let mut widths=Vec::new(); let mut selected=2usize;
        for (index,candidate) in candidates.iter().enumerate() {
            let text=wide(candidate); let mut measure:RECT=RECT{left:0,top:0,right:0,bottom:0};
            DrawTextW(hdc,text.as_ptr(),-1,&mut measure,DT_CALCRECT|DT_SINGLELINE); widths.push(measure.right);
            if selected==2 && measure.right<=available { selected=index; }
        }
        release_ui_font(hdc,previous,font); ReleaseDC(null_mut(),hdc);
        let name=match selected {0=>"full",1=>"medium",_=>"minimal"};
        let _=fs::write(path,format!("layout={}\navailable={}\nfull_width={}\nmedium_width={}\nminimal_width={}\n",name,available,widths[0],widths[1],widths[2]));
    }
}

fn main() {
    uia::init_dpi_awareness();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str)==Some("--apply-update") { std::process::exit(run_update_helper(&args)); }
    if args.get(1).map(String::as_str) == Some("--probe") {
        let path = args.get(2).cloned().unwrap_or_else(|| "probe.txt".into());
        let hint = args.get(3).cloned().unwrap_or_else(read_model_hint);
        uia::write_probe(&path, hint);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--diagnose-uia") {
        let path = args.get(2).cloned().unwrap_or_else(|| "uia-diagnostic.txt".into());
        let hint = args.get(3).cloned().unwrap_or_else(read_model_hint);
        uia::write_diagnostic(&path, hint);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--balance-check") {
        let path = args.get(2).cloned().unwrap_or_else(|| "balance-check.txt".into());
        write_balance_check(&path);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--usage-check") {
        let path = args.get(2).cloned().unwrap_or_else(|| "usage-check.txt".into());
        write_usage_check(&path);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--update-asset-check") {
        let path=args.get(2).cloned().unwrap_or_else(||"update-asset-check.txt".into()); write_update_asset_check(&path); return;
    }
    if args.get(1).map(String::as_str) == Some("--active-thread-check") {
        let path = args.get(2).cloned().unwrap_or_else(|| "active-thread-check.txt".into());
        write_active_thread_check(&path);
        return;
    }
    if args.get(1).map(String::as_str) == Some("--layout-check") {
        let path = args.get(2).cloned().unwrap_or_else(|| "layout-check.txt".into());
        write_layout_check(&path);
        return;
    }
    cleanup_update_residue();
    unsafe {
        let cls=wide("CodexContextHub");
        // Replace a previously running instance started from a different file name.
        let old=FindWindowW(cls.as_ptr(),null_mut());
        if !old.is_null() {
            PostMessageW(old,WM_CLOSE,0,0);
            for _ in 0..20 {
                if FindWindowW(cls.as_ptr(),null_mut()).is_null() { break; }
                thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        let app=Box::new(App{view:Arc::new(Mutex::new(View::default())),placement:Arc::new(Mutex::new(uia::Placement::default())),last_usage_fetch:Mutex::new(None),last_balance_fetch:Mutex::new(None),settings_hwnd:Mutex::new(0),appearance:Mutex::new(Appearance::default()),update_state:Arc::new(Mutex::new(update::UpdateState::Idle)),update_hwnd:Mutex::new(0),update_cancel:Arc::new(AtomicBool::new(false))}); let placement=app.placement.clone(); let update_state=app.update_state.clone(); let app_ptr=Box::into_raw(app);
        let hinst=GetModuleHandleW(null_mut());
        let wc=WNDCLASSW{style:0,lpfnWndProc:Some(wndproc),cbClsExtra:0,cbWndExtra:0,hInstance:hinst,hIcon:app_icon(),hCursor:LoadCursorW(null_mut(),IDC_ARROW),hbrBackground:(COLOR_WINDOW+1) as HBRUSH,lpszMenuName:null_mut(),lpszClassName:cls.as_ptr()};
        RegisterClassW(&wc);
        let title=wide("Codex Context Hub");
        let hwnd=CreateWindowExW(WS_EX_LAYERED|WS_EX_TOOLWINDOW|WS_EX_NOACTIVATE|WS_EX_TOPMOST,cls.as_ptr(),title.as_ptr(),WS_POPUP,100,100,480,34,null_mut(),null_mut(),hinst,app_ptr as *mut c_void);
        // WS_EX_LAYERED windows stay invisible until an explicit layered-window attribute is set.
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        SetWindowLongPtrW(hwnd,GWLP_USERDATA,app_ptr as isize); SetTimer(hwnd,TIMER_REFRESH,1000,None); add_tray_icon(hwnd);
        if let Some(message)=consume_update_error(){*update_state.lock().unwrap()=update::UpdateState::Failed{message,release:None};} else {request_update_check(update_state,hwnd as isize);}
        let wake_hwnd=hwnd as isize;
        let model_hint=read_model_hint();
        uia::run(placement, move || { PostMessageW(wake_hwnd as HWND,WM_APP_PLACE,0,0); }, model_hint);
        // The UIA worker owns every query and only posts a placement when it actually changes.
        ShowWindow(hwnd,SW_HIDE);
        let mut msg:MSG=std::mem::zeroed(); while GetMessageW(&mut msg,null_mut(),0,0)>0 {TranslateMessage(&msg);DispatchMessageW(&msg);} drop(Box::from_raw(app_ptr));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_uses_current_deepseek_provider_only() {
        let config=parse_codex_config(r#"
model = "deepseek-flash"
model_provider = "custom"

[model_providers.other]
base_url = "https://example.invalid"
experimental_bearer_token = "wrong-token"

[model_providers.custom]
base_url = "https://api.deepseek.com"
experimental_bearer_token = "synthetic-token"
"#);
        assert_eq!(config.model, "deepseek-flash");
        assert_eq!(credential_from_config(&config).as_deref(), Some("synthetic-token"));
    }

    #[test]
    fn non_deepseek_provider_does_not_reuse_another_token() {
        let config=parse_codex_config(r#"
model = "gpt-test"
model_provider = "openai"

[model_providers.openai]
base_url = "https://api.openai.com/v1"
experimental_bearer_token = "synthetic-token"

[model_providers.deepseek]
base_url = "https://api.deepseek.com"
experimental_bearer_token = "other-token"
"#);
        assert!(credential_from_config(&config).is_none());
    }

    #[test]
    fn balance_formats_official_currency_without_estimating() {
        let body=r#"{"balance_infos":[{"currency":"CNY","total_balance":"98.76"},{"currency":"USD","total_balance":"3.00"}]}"#;
        assert_eq!(balance_from_json(body).as_deref(), Some("余额 ¥98.76"));
        let usd=r#"{"balance_infos":[{"currency":"USD","total_balance":3.5}]}"#;
        assert_eq!(balance_from_json(usd).as_deref(), Some("余额 $3.50"));
        assert!(balance_from_json("{\"balance_infos\":[]}").is_none());
    }

    fn temp_rollout(name: &str, body: &str)->PathBuf {
        let path=std::env::temp_dir().join(format!("codex-context-hub-{}-{}.jsonl",name,std::process::id()));
        fs::write(&path,body).unwrap(); path
    }

    #[test]
    fn rollout_stats_count_turns_steps_and_deduplicated_usage() {
        let path=temp_rollout("stats",concat!(
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-1\"}}\n",
            "{\"type\":\"token_usage_record\",\"payload\":{\"response_id\":\"r1\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":50,\"output_tokens\":20}}}\n",
            "{\"type\":\"token_usage_record\",\"payload\":{\"response_id\":\"r1\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":50,\"output_tokens\":20}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"turn-2\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"call-1\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"custom_tool_call\",\"call_id\":\"call-2\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call-1\"}}\n"
        ));
        let mut cache=RolloutCache::default(); cache.update(&path); let _=fs::remove_file(path); let (input,cached,output)=cache.usage();
        assert_eq!((cache.turns.len(),cache.tools.len(),input,cached,output,input+output),(2,2,100,50,20,120));
    }

    #[test]
    fn token_count_snapshot_is_used_when_records_are_absent() {
        let path=temp_rollout("fallback","{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"last_token_usage\":{\"input_tokens\":30,\"cached_input_tokens\":10,\"output_tokens\":5}}}}\n");
        let mut cache=RolloutCache::default(); cache.update(&path); let _=fs::remove_file(path); let (input,cached,output)=cache.usage();
        assert_eq!((cache.turns.len(),cache.tools.len(),input,cached,output),(0,0,30,10,5));
    }

    #[test]
    fn rollout_cache_reads_only_appended_lines() {
        let path=temp_rollout("incremental","{\"type\":\"token_usage_record\",\"payload\":{\"response_id\":\"r1\",\"usage\":{\"input_tokens\":10,\"cached_input_tokens\":5,\"output_tokens\":2}}}\n");
        let mut cache=RolloutCache::default(); cache.update(&path); assert_eq!(cache.usage(),(10,5,2));
        let mut file=fs::OpenOptions::new().append(true).open(&path).unwrap(); use std::io::Write; writeln!(file,"{{\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"r2\",\"usage\":{{\"input_tokens\":20,\"cached_input_tokens\":10,\"output_tokens\":3}}}}}}").unwrap();
        cache.update(&path); let _=fs::remove_file(path); assert_eq!(cache.usage(),(30,15,5));
    }

    #[test]
    fn view_layout_preserves_full_metrics_when_it_fits_and_minimizes_to_cache_balance() {
        let view=View{usage:UsageSnapshot{turns:21,steps:365,input_tokens:20_000_000,cached_input_tokens:19_400_000,output_tokens:6_500_000},balance:"余额 ¥98.76".into()};
        let candidates=view_candidates(&view);
        assert!(candidates[0].contains("21轮365步"));
        assert!(candidates[0].contains("26.5M tok"));
        assert!(candidates[0].contains("缓存97%"));
        assert_eq!(candidates[2],"缓存97% · 余额 ¥98.76");
    }

    #[test]
    fn startup_command_quotes_the_current_executable() {
        assert_eq!(startup_command(r"C:\Program Files\Codex Context Hub\app.exe"),r#""C:\Program Files\Codex Context Hub\app.exe""#);
        assert_eq!(RUN_VALUE,"CodexContextHub");
        assert!(RUN_KEY.starts_with("Software\\Microsoft\\Windows\\CurrentVersion\\Run"));
    }

    #[test]
    fn startup_toggle_changes_its_painted_state_when_clicked() {
        unsafe {
            let instance=GetModuleHandleW(null_mut());
            let class=wide("CodexContextHubSettingsToggleTest");
            let wc=WNDCLASSW{style:0,lpfnWndProc:Some(settings_proc),cbClsExtra:0,cbWndExtra:0,hInstance:instance,hIcon:app_icon(),hCursor:LoadCursorW(null_mut(),IDC_ARROW),hbrBackground:(COLOR_BTNFACE+1) as HBRUSH,lpszMenuName:null_mut(),lpszClassName:class.as_ptr()};
            assert_ne!(RegisterClassW(&wc),0);
            let title=wide("Codex Context Hub Settings Toggle Test");
            let hwnd=CreateWindowExW(0,class.as_ptr(),title.as_ptr(),WS_OVERLAPPED,0,0,438,304,null_mut(),null_mut(),instance,null_mut());
            assert!(!hwnd.is_null());
            let toggle=GetDlgItem(hwnd,CHECK_STARTUP_ID);
            assert!(!toggle.is_null());
            let before=startup_toggle_checked(toggle);
            SendMessageW(toggle,BM_CLICK,0,0);
            assert_eq!(startup_toggle_checked(toggle),!before);
            SendMessageW(toggle,BM_CLICK,0,0);
            assert_eq!(startup_toggle_checked(toggle),before);
            DestroyWindow(hwnd);
            UnregisterClassW(class.as_ptr(),instance);
        }
    }

    #[test]
    fn failed_startup_save_reports_error_and_does_not_close_settings() {
        let mut showed_error=false;
        assert!(!persist_startup_setting(true,|enabled|{assert!(enabled);false},||showed_error=true));
        assert!(showed_error);
        showed_error=false;
        assert!(persist_startup_setting(false,|enabled|{assert!(!enabled);true},||showed_error=true));
        assert!(!showed_error);
    }

    #[test]
    fn dominant_color_matches_composer_background() {
        let dark=rgb(54,54,54); let white=rgb(255,255,255);
        assert_eq!(dominant_color(&[dark,white,dark,0xffff_ffff,dark]),Some(dark));
        assert_eq!(foreground_for(dark),rgb(220,220,220));
        assert_eq!(foreground_for(white),rgb(102,102,107));
    }

    #[test]
    fn status_strip_suppresses_background_erase() {
        unsafe { assert_eq!(wndproc(null_mut(),WM_ERASEBKGND,0,0),1); }
    }

    #[test]
    fn status_strip_double_buffer_renders_the_theme_background() {
        unsafe {
            let screen=GetDC(null_mut()); assert!(!screen.is_null());
            let dc=CreateCompatibleDC(screen); assert!(!dc.is_null());
            let bitmap=CreateCompatibleBitmap(screen,400,40); assert!(!bitmap.is_null());
            let previous=SelectObject(dc,bitmap);
            let appearance=Appearance{background:rgb(24,24,24),foreground:rgb(220,220,220)};
            let view=View{usage:UsageSnapshot{turns:34,steps:941,input_tokens:300_000_000,cached_input_tokens:300_000_000,output_tokens:0},balance:"余额 ¥99.99".into()};
            paint_status(dc,RECT{left:0,top:0,right:400,bottom:40},appearance,true,&view);
            assert_eq!(GetPixel(dc,0,0),appearance.background);
            SelectObject(dc,previous); DeleteObject(bitmap as HGDIOBJ); DeleteDC(dc); ReleaseDC(null_mut(),screen);
        }
    }

    #[test]
    fn active_route_uses_the_current_owner_scope() {
        let owner="\"signed-out\"";
        let route=r#"{"route":"/local/01a2a5d3-eec1-7ed2-a4f6-cfae78b92fc9","row":{"sidebarThreadLocationId":"chats"}}"#;
        assert_eq!(parse_active_thread(owner,route).as_deref(),Some("01a2a5d3-eec1-7ed2-a4f6-cfae78b92fc9"));
        assert!(parse_active_thread(owner,r#"{"route":"/settings/general"}"#).is_none());
        assert!(parse_active_thread(owner,r#"{"route":"/local/not-a-thread"}"#).is_none());
    }

    #[test]
    fn progress_is_clamped_to_zero_through_one_hundred() {
        assert_eq!(update_percent(0,0),0);
        assert_eq!(update_percent(0,100),0);
        assert_eq!(update_percent(50,100),50);
        assert_eq!(update_percent(200,100),100);
    }

    #[test]
    fn update_replaces_target_through_same_directory_temp_file() {
        let dir=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("codex-context-hub-update-test-{}",std::process::id())); let _=fs::remove_dir_all(&dir); fs::create_dir_all(&dir).unwrap();
        let staged=dir.join("staged.exe"); let target=dir.join("target.exe"); fs::write(&staged,b"new-version").unwrap(); fs::write(&target,b"old-version").unwrap();
        replace_file_atomically(&staged,&target).unwrap(); assert_eq!(fs::read(&target).unwrap(),b"new-version");
        let leftovers=fs::read_dir(&dir).unwrap().flatten().filter(|entry|entry.file_name().to_string_lossy().contains(".update-")).count(); assert_eq!(leftovers,0); let _=fs::remove_dir_all(dir);
    }

    #[test]
    fn update_residue_cleanup_only_removes_files_owned_by_dead_processes() {
        assert_eq!(updater_helper_pid("CodexContextHub-updater-1234.exe"),Some(1234));
        assert_eq!(updater_helper_pid("Other-updater-1234.exe"),None);
        assert_eq!(updater_helper_pid("CodexContextHub-updater-1234.tmp"),None);
        assert_eq!(update_part_pid("CodexContextHub-v1.1.1.10.exe.part"),Some(10));
        assert_eq!(update_part_pid("checksum.10.part"),Some(10));
        assert_eq!(update_part_pid("diagnostic-update.10.exe.part"),Some(10));
        assert_eq!(update_part_pid("diagnostic-checksum.10.part"),Some(10));
        assert_eq!(update_part_pid("checksum.part"),None);

        let root=PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("codex-context-hub-cleanup-test-{}",std::process::id()));
        let temp_dir=root.join("temp"); let cache_dir=root.join("cache"); let _=fs::remove_dir_all(&root); fs::create_dir_all(&temp_dir).unwrap(); fs::create_dir_all(&cache_dir).unwrap();
        for name in ["CodexContextHub-updater-10.exe","CodexContextHub-updater-20.exe","unrelated.tmp"] { fs::write(temp_dir.join(name),b"x").unwrap(); }
        for name in ["CodexContextHub-v1.1.1.10.exe.part","checksum.20.part","checksum.part","unrelated.txt"] { fs::write(cache_dir.join(name),b"x").unwrap(); }

        cleanup_residue_in(&temp_dir,&cache_dir,|pid|pid==20);

        assert!(!temp_dir.join("CodexContextHub-updater-10.exe").exists());
        assert!(temp_dir.join("CodexContextHub-updater-20.exe").exists());
        assert!(temp_dir.join("unrelated.tmp").exists());
        assert!(!cache_dir.join("CodexContextHub-v1.1.1.10.exe.part").exists());
        assert!(cache_dir.join("checksum.20.part").exists());
        assert!(cache_dir.join("checksum.part").exists());
        assert!(cache_dir.join("unrelated.txt").exists());
        let _=fs::remove_dir_all(&root);
    }
}


