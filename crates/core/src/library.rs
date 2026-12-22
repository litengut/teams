use chatsvc::assignments::{Assignment, Class, WorkTab};
use graph::{DriveEntry, DriveFolder, UploadDestination, UploadedFile};

use crate::engine::{Conversation, SyncEngine};
use crate::error::{Error, Result};
use crate::remote::Remote;

impl<R: Remote> SyncEngine<R> {
    /// The classes of a school account, empty for everybody else.
    pub async fn classes(&self) -> Result<Vec<Class>> {
        self.remote.classes().await
    }

    /// The work under one Assignments tab, of `class_id` or of every class.
    pub async fn class_work(
        &self,
        tab: WorkTab,
        teacher: bool,
        class_id: Option<&str>,
    ) -> Result<Vec<Assignment>> {
        self.remote.class_work(tab, teacher, class_id).await
    }

    pub async fn channel_library_root(&self, channel_id: &str) -> Result<DriveEntry> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a library for a chat"));
        };
        self.remote.channel_files_root(&team_id, channel_id).await
    }

    pub async fn channel_tab_web_url(
        &self,
        channel_id: &str,
        tab_id: &str,
    ) -> Result<Option<String>> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a tab link for a chat"));
        };
        self.remote
            .channel_tab_web_url(&team_id, channel_id, tab_id)
            .await
    }

    pub async fn channel_member_count(&self, channel_id: &str) -> Result<usize> {
        let Conversation::Channel { team_id } = self.resolve(channel_id).await? else {
            return Err(Error::Unsupported("a member count for a chat"));
        };
        self.remote.channel_member_count(&team_id, channel_id).await
    }

    pub async fn team_members(&self, team_id: &str) -> Result<Vec<graph::Member>> {
        let general_channel_id = self
            .store
            .team_thread_id(team_id)?
            .ok_or(Error::Unsupported("a team without its General channel"))?;
        self.remote
            .channel_members(team_id, &general_channel_id)
            .await
    }

    pub async fn library_children(&self, folder: &DriveFolder) -> Result<Vec<DriveEntry>> {
        self.remote.list_children(folder).await
    }

    pub async fn create_library_folder(
        &self,
        parent: &DriveFolder,
        name: &str,
    ) -> Result<DriveEntry> {
        self.remote.create_folder(parent, name).await
    }

    pub async fn upload_to_library(
        &self,
        folder: &DriveFolder,
        file_name: &str,
        bytes: &[u8],
        progress: impl Fn(u8) + Send + Sync,
    ) -> Result<UploadedFile> {
        self.remote
            .upload_file(
                &UploadDestination::Folder(folder.clone()),
                file_name,
                bytes,
                &progress,
            )
            .await
    }
}

impl SyncEngine<graph::Graph> {
    pub async fn assignment_attachment(
        &self,
        resource: &chatsvc::assignments::Resource,
    ) -> Result<chatsvc::assignments::Attachment> {
        Ok(resource.resource.resolve(self.remote().session()).await?)
    }

    pub async fn assignment_detail(
        &self,
        item: &Assignment,
        teacher: bool,
    ) -> Result<chatsvc::assignments::AssignmentDetail> {
        let user = if teacher {
            None
        } else {
            Some(self.my_user_id().await?)
        };
        Ok(
            chatsvc::assignments::Assignments::new(self.remote().session())
                .detail(item, user.as_deref())
                .await?,
        )
    }

    pub async fn attach_assignment_file(
        &self,
        detail: &chatsvc::assignments::AssignmentDetail,
        name: &str,
        bytes: &[u8],
    ) -> Result<chatsvc::assignments::Resource> {
        let user = self.my_user_id().await?;
        let service = chatsvc::assignments::Assignments::new(self.remote().session());
        let (drive_id, item_id) = service.folder(detail, &user).await?;
        let file = self
            .upload_to_library(&DriveFolder { drive_id, item_id }, name, bytes, |_| {})
            .await?;
        let attached = service
            .attach(detail, &user, &file.name, &file.drive_id, &file.item_id)
            .await;
        // Refused for good: take the upload back, so that a retry does not leave a second copy.
        // After any other failure the file may still be registered, so it stays.
        if let Err(chatsvc::Error::Session(session::Error::Api { status, .. })) = &attached
            && matches!(status, 400..=407 | 409..=428)
        {
            let _ = self.discard_attachment(&file).await;
        }
        Ok(attached?)
    }

    pub async fn turn_in_assignment(
        &self,
        detail: &chatsvc::assignments::AssignmentDetail,
    ) -> Result<chatsvc::assignments::Submission> {
        let user = self.my_user_id().await?;
        Ok(
            chatsvc::assignments::Assignments::new(self.remote().session())
                .turn_in(detail, &user)
                .await?,
        )
    }
}
