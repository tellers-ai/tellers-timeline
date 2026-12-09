use std::sync::{Mutex, MutexGuard};

use pyo3::{
    create_exception,
    exceptions::{PyRuntimeError, PyValueError},
    prelude::*,
};
use serde::{de::DeserializeOwned, Serialize};
use tellers_timeline_core::{
    check_change, EditCommand, EditError, EditPolicy, EditRevision, TimelineEditor,
};

use super::{json_from_python, json_to_python, PyTimeline};

create_exception!(tellers_timeline, TimelineEditError, PyValueError);

#[pyclass(name = "TimelineEditor")]
pub(super) struct PyTimelineEditor {
    inner: Mutex<TimelineEditor>,
}

#[pymethods]
impl PyTimelineEditor {
    #[new]
    #[pyo3(signature = (timeline, timeline_revision=0, policy_revision=0))]
    fn new(timeline: PyTimeline, timeline_revision: u64, policy_revision: u64) -> Self {
        Self {
            inner: Mutex::new(TimelineEditor::at_revision(
                timeline.inner,
                EditRevision {
                    timeline: timeline_revision,
                    policy: policy_revision,
                },
            )),
        }
    }

    /// A snapshot of the committed timeline.
    #[getter]
    fn timeline(&self) -> PyResult<PyTimeline> {
        Ok(PyTimeline {
            inner: self.lock()?.timeline().clone(),
        })
    }

    #[getter]
    fn revision(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        encode(py, &self.lock()?.revision())
    }

    /// The host calls this when its set of assigned edit policies changes.
    fn advance_policy_revision(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let revision = self
            .lock()?
            .advance_policy_revision()
            .map_err(|error| edit_error(py, error))?;
        encode(py, &revision)
    }

    /// Preview protected spans in the selected composition's clock.
    #[pyo3(signature = (policy, composition_path=Vec::new()))]
    fn locked_ranges(
        &self,
        py: Python<'_>,
        policy: &Bound<'_, PyAny>,
        composition_path: Vec<String>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let policy = decode::<EditPolicy>(policy)?;
        let ranges = py
            .detach(|| Ok::<_, PyErr>(self.lock()?.locked_ranges(&policy, &composition_path)))?
            .map_err(|error| edit_error(py, error))?;
        ranges.iter().map(|range| encode(py, range)).collect()
    }

    /// Apply a batch using a host-supplied policy and the snapshot revisions.
    fn apply(
        &self,
        py: Python<'_>,
        expected_revision: &Bound<'_, PyAny>,
        policy: &Bound<'_, PyAny>,
        commands: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let expected = decode::<EditRevision>(expected_revision)?;
        let policy = decode::<EditPolicy>(policy)?;
        let commands = decode::<Vec<EditCommand>>(commands)?;
        let outcome = py
            .detach(|| Ok::<_, PyErr>(self.lock()?.apply(expected, &policy, &commands)))?
            .map_err(|error| edit_error(py, error))?;
        encode(py, &outcome)
    }
}

/// Check a change made outside `TimelineEditor` (`before` to `after`) against
/// `policy`: raises `TimelineEditError` with code `change_policy_violation`
/// and the broken rules in `violations`, or `invalid_policy` when a rule does
/// not resolve in `before`.
#[pyfunction(name = "check_timeline_change")]
pub(super) fn py_check_timeline_change(
    py: Python<'_>,
    before: PyRef<'_, PyTimeline>,
    after: PyRef<'_, PyTimeline>,
    policy: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let policy = decode::<EditPolicy>(policy)?;
    let (before, after) = (&before.inner, &after.inner);
    py.detach(|| check_change(before, after, &policy))
        .map_err(|error| edit_error(py, error))
}

impl PyTimelineEditor {
    fn lock(&self) -> PyResult<MutexGuard<'_, TimelineEditor>> {
        self.inner
            .lock()
            .map_err(|_| PyRuntimeError::new_err("timeline editor lock was poisoned"))
    }
}

fn decode<T: DeserializeOwned>(input: &Bound<'_, PyAny>) -> PyResult<T> {
    serde_json::from_value(json_from_python(input)?)
        .map_err(|error| PyValueError::new_err(error.to_string()))
}

fn encode(py: Python<'_>, value: &impl Serialize) -> PyResult<Py<PyAny>> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::Object(map)) => json_to_python(py, &map),
        Ok(_) => Err(PyValueError::new_err("expected an edit result object")),
        Err(error) => Err(PyValueError::new_err(error.to_string())),
    }
}

fn edit_error(py: Python<'_>, error: EditError) -> PyErr {
    let exception = TimelineEditError::new_err(error.to_string());
    let result = (|| -> PyResult<()> {
        let data = encode(py, &error)?;
        let value = exception.value(py);
        value.setattr("details", data.bind(py))?;
        value.setattr("code", data.bind(py).get_item("code")?)?;
        if matches!(
            error,
            EditError::EditPolicyViolation { .. } | EditError::ChangePolicyViolation { .. }
        ) {
            value.setattr("violations", data.bind(py).get_item("violations")?)?;
        } else {
            value.setattr("violations", pyo3::types::PyList::empty(py))?;
        }
        Ok(())
    })();
    result.err().unwrap_or(exception)
}
