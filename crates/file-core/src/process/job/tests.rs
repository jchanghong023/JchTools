use super::{attach_and_resume, JobApi};
use std::cell::RefCell;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Create,
    Configure,
    Assign,
    Snapshot,
    Open(u32),
    Resume(u32),
    CloseJob,
    CloseThread,
}

struct Kernel {
    steps: RefCell<Vec<Step>>,
    fail_at: Option<Step>,
    entries: [(u32, u32); 3],
}

impl Kernel {
    fn step(&self, step: Step) -> io::Result<()> {
        self.steps.borrow_mut().push(step);
        if self.fail_at == Some(step) {
            Err(io::Error::from_raw_os_error(5))
        } else {
            Ok(())
        }
    }
}

// The fake kernel handles are owned tokens, so failing at any stage exercises the same RAII path.
struct Handle<'a> {
    steps: &'a RefCell<Vec<Step>>,
    close: Step,
    id: u32,
}

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        self.steps.borrow_mut().push(self.close);
    }
}

impl<'a> JobApi for &'a Kernel {
    type Job = Handle<'a>;
    type Thread = Handle<'a>;
    type Threads = std::array::IntoIter<(u32, u32), 3>;

    fn create(&self) -> io::Result<Self::Job> {
        self.step(Step::Create)?;
        Ok(Handle { steps: &self.steps, close: Step::CloseJob, id: 42 })
    }

    fn configure(&self, _: &Self::Job) -> io::Result<()> {
        self.step(Step::Configure)
    }

    fn assign(&self, _: &Self::Job) -> io::Result<()> {
        self.step(Step::Assign)
    }

    fn threads(&self) -> io::Result<Self::Threads> {
        self.step(Step::Snapshot)?;
        Ok(self.entries.into_iter())
    }

    fn open_thread(&self, id: u32) -> io::Result<Self::Thread> {
        self.step(Step::Open(id))?;
        Ok(Handle { steps: &self.steps, close: Step::CloseThread, id })
    }

    fn resume(&self, thread: &Self::Thread) -> io::Result<()> {
        self.step(Step::Resume(thread.id))
    }
}

const CHILD_PID: u32 = 23;
const CHILD_TID: u32 = 77;
const ENTRIES: [(u32, u32); 3] = [(12, 23), (CHILD_PID, CHILD_TID), (34, 55)];
const STEPS: [Step; 6] = [
    Step::Create,
    Step::Configure,
    Step::Assign,
    Step::Snapshot,
    Step::Open(CHILD_TID),
    Step::Resume(CHILD_TID),
];

#[test]
fn resumes_only_the_matching_thread_after_configuring_and_assigning_job() -> anyhow::Result<()> {
    let kernel = Kernel { steps: RefCell::default(), fail_at: None, entries: ENTRIES };
    let job = attach_and_resume(&&kernel, CHILD_PID)?;
    let mut expected = STEPS.to_vec();
    expected.push(Step::CloseThread);
    assert_eq!(*kernel.steps.borrow(), expected, "the job must outlive attachment");
    drop(job);
    expected.push(Step::CloseJob);
    assert_eq!(kernel.steps.into_inner(), expected);
    Ok(())
}

#[test]
fn attachment_failure_aborts_and_releases_only_the_handles_already_owned() {
    for (index, message) in [
        "无法创建查询进程组",
        "无法配置查询进程组",
        "无法加入查询进程组",
        "无法查询暂停进程的线程",
        "无法打开暂停进程的线程",
        "无法恢复查询进程",
    ].into_iter().enumerate() {
        let kernel = Kernel { steps: RefCell::default(), fail_at: Some(STEPS[index]), entries: ENTRIES };
        let Err(error) = attach_and_resume(&&kernel, CHILD_PID) else { panic!("{message}"); };
        assert_eq!(error.to_string(), message);
        assert_eq!(error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error), Some(5));
        let mut expected = STEPS[..=index].to_vec();
        if index == 5 { expected.push(Step::CloseThread); }
        if index != 0 { expected.push(Step::CloseJob); }
        assert_eq!(kernel.steps.into_inner(), expected, "{message}");
    }
}

#[test]
fn missing_initial_thread_does_not_open_or_resume_an_unrelated_thread() {
    let kernel = Kernel { steps: RefCell::default(), fail_at: None, entries: ENTRIES };
    let Err(error) = attach_and_resume(&&kernel, 777) else { panic!("accepted missing thread"); };
    assert!(error.to_string().contains("找不到暂停查询进程的初始线程"));
    let mut expected = STEPS[..4].to_vec();
    expected.push(Step::CloseJob);
    assert_eq!(kernel.steps.into_inner(), expected);
}
