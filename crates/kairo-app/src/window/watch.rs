use super::*;
use std::{collections::HashSet, time::Duration};
#[derive(Default)]
pub(super) struct Watch {
	monitor: RefCell<Option<gio::FileMonitor>>,
	changed: RefCell<HashSet<gio::File>>,
	task: RefCell<Option<glib::JoinHandle<()>>>,
}
impl Watch {
	pub fn cancel_batch(&self) {
		self.changed.borrow_mut().clear();
		if let Some(task) = self.task.take() {
			task.abort();
		}
	}
}
impl Browser {
	pub(super) fn watch_folder(self: &Rc<Self>, folder: &gio::File) {
		self.watch.cancel_batch();
		if let Some(m) = self.watch.monitor.take() {
			m.cancel();
		}
		if !folder.is_native() || self.collection(folder).is_some() {
			return;
		}
		let Ok(monitor) =
			folder.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
		else {
			return;
		};
		monitor.connect_changed(clone!(#[weak(rename_to=b)] self,#[strong] folder,move|_,file,other,_|{
 if b.operation.borrow().is_some(){return}
 for f in [Some(file),other].into_iter().flatten(){
 if f.parent().is_some_and(|p|p.equal(&folder)){b.watch.changed.borrow_mut().insert(f.clone());}
 }
 if b.watch.task.borrow().is_some(){return}
 b.watch.task.replace(Some(glib::spawn_future_local(clone!(#[weak] b,#[strong] folder,async move{
 loop{
 glib::timeout_future(Duration::from_millis(180)).await;
 if b.loading.borrow().is_some(){continue}
 let changed=b.watch.changed.take();
 if changed.is_empty(){break}
 if changed.len()>64{
 b.watch.task.take();
 if !b.search_results.active(){b.refresh();}
 return;
 }
 for file in changed{
 let Some(name)=file.basename() else{continue};
 let result=file.query_info_future("standard::name,standard::display-name,standard::type,standard::is-hidden,standard::is-symlink,standard::size,standard::icon,standard::content-type,time::modified,time::modified-usec",gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,glib::Priority::LOW).await;
 let position=b.entries.iter::<glib::BoxedAnyObject>().position(|item|item.is_ok_and(|v|v.borrow::<views::Entry>().info.name()==name));
 match result{
 Ok(info)=>{let entry=views::Entry::in_folder(info,&folder);
 if let Some(i)=position{b.entries.splice(i as u32,1,&[entry]);}else{b.entries.append(&entry);}}
 Err(e) if e.matches(gio::IOErrorEnum::NotFound)=>if let Some(i)=position{b.entries.remove(i as u32)},
 _=>{}
 }
 }
 if b.watch.changed.borrow().is_empty(){break}
 }
 b.watch.task.take();
 }))));
 }));
		self.watch.monitor.replace(Some(monitor));
	}
}
