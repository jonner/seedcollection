//! Commands related to seed [Sample]s
use crate::{
    cli::{SampleCommands, SampleSortField},
    output::{
        self,
        rows::{SampleRow, SampleRowDetails, SampleRowFull},
        table::SeedctlTable,
    },
    prompt::{Error, SourceIdPrompt, TaxonIdPrompt, prompt_source},
};
use anyhow::{Result, anyhow};
use libseed::{
    Error::{AuthUserNotFound, DatabaseError},
    core::{
        database::Database,
        loadable::{ExternalRef, Loadable},
        query::{
            SortOrder, SortSpec, SortSpecs,
            filter::{Cmp, and, or},
        },
    },
    sample::{self, Certainty, Sample},
    user::User,
};

/// Handle the `seedctl samples` command and its subcommands
pub(crate) async fn handle_command(
    command: SampleCommands,
    user: User,
    db: &Database,
) -> Result<()> {
    match command {
        SampleCommands::List {
            user: useronly,
            filter,
            sort,
            reverse,
            all,
            output,
            rank,
        } => {
            let mut builder = and();
            if let Some(s) = filter {
                let fbuilder = or()
                    .push(sample::taxon_name_like(&s))
                    .push(sample::Filter::SourceName(Cmp::Like, s.clone()))
                    .push(sample::Filter::Notes(Cmp::Like, s.clone()));
                builder = builder.push(fbuilder.build());
            };
            if !all {
                builder = builder.push(sample::Filter::Quantity(Cmp::NotEqual, 0.0))
            }
            if let Some(rank) = rank {
                builder = builder.push(sample::Filter::TaxonRank(Cmp::NotLessThan, rank))
            }
            let sort = sort.map(|vec| {
                let order = match reverse {
                    true => SortOrder::Descending,
                    false => SortOrder::Ascending,
                };
                SortSpecs(
                    vec.iter()
                        .map(|v| match v {
                            SampleSortField::Id => {
                                &[sample::SortField::Id] as &[sample::SortField]
                            }
                            SampleSortField::Taxon => &[sample::SortField::TaxonSequence],
                            SampleSortField::Name => &[sample::SortField::TaxonName],
                            SampleSortField::Source => &[sample::SortField::SourceName],
                            SampleSortField::Date => &[sample::SortField::CollectionDate],
                        })
                        .fold(Vec::new(), |mut acc, val| {
                            acc.extend_from_slice(val);
                            acc
                        })
                        .iter()
                        .map(|field| SortSpec::new(field.clone(), order))
                        .collect(),
                )
            });
            if useronly {
                builder = builder.push(sample::Filter::UserId(user.id));
            }
            let filter = builder.build();
            let samples = Sample::load_all(Some(filter), sort, None, db).await?;
            let str = match output.full {
                true => format_full_samples(samples, output.format)?,
                false => {
                    let records = samples.into_iter().filter_map(|s| SampleRow::new(s).ok());
                    output::format_seq(records, output.format)?
                }
            };
            println!("{str}",);
            Ok(())
        }
        SampleCommands::Show { id, output } => match Sample::load(id, db).await {
            Ok(mut sample) => {
                let str = output::format_one(
                    SampleRowDetails::new(&mut sample, db).await?,
                    output.format,
                )?;
                println!("{str}");
                Ok(())
            }
            Err(DatabaseError(sqlx::Error::RowNotFound)) => {
                println!("Sample {id} not found");
                Ok(())
            }
            Err(e) => Err(e.into()),
        },
        SampleCommands::Add {
            taxon,
            source,
            month,
            year,
            quantity,
            notes,
            uncertain,
            userid,
        } => {
            let userid = match userid {
                Some(id) => {
                    let _ = Sample::load(id, db).await.map_err(|_| AuthUserNotFound)?;
                    id
                }
                None => user.id,
            };
            let mut sample = if taxon.is_none()
                && source.is_none()
                && month.is_none()
                && year.is_none()
                && quantity.is_none()
                && notes.is_none()
                && !uncertain
            {
                let taxon = TaxonIdPrompt::new("Taxon:", db).prompt()?;
                let source = match SourceIdPrompt::new("Source:", userid, db).prompt() {
                    Ok(id) => id,
                    Err(Error::Prompt(inquire::InquireError::OperationCanceled)) => {
                        if inquire::Confirm::new("Would you like to create a new source?")
                            .prompt()?
                        {
                            let mut source = prompt_source(userid)?;
                            let newid = source.insert(db).await?;
                            Ok(*newid)
                        } else {
                            Err(anyhow!("No source specified"))
                        }?
                    }
                    e => e?,
                };
                let now = time::OffsetDateTime::now_local()?;
                let month = month_prompt()
                    .with_default(now.date().month())
                    .prompt_skippable()?;
                let year = inquire::CustomType::<u32>::new("Year:")
                    .with_default(now.date().year().try_into().unwrap())
                    .prompt_skippable()?;
                let quantity =
                    inquire::CustomType::<f64>::new("Quantity (grams):").prompt_skippable()?;
                let notes = inquire::Text::new("Notes:").prompt_skippable()?;
                let certainty = match inquire::Confirm::new("Uncertain ID?")
                    .with_default(false)
                    .prompt()?
                {
                    true => Certainty::Uncertain,
                    _ => Certainty::Certain,
                };

                if !inquire::Confirm::new("Save to database?")
                    .with_default(false)
                    .prompt()?
                {
                    return Err(anyhow!("Aborted"));
                }

                Sample::new(
                    taxon, userid, source, month, year, quantity, notes, certainty,
                )
            } else {
                let certainty = match uncertain {
                    true => Certainty::Uncertain,
                    _ => Certainty::Certain,
                };
                Sample::new(
                    taxon.ok_or_else(|| anyhow!("Taxon not specified"))?,
                    userid,
                    source.ok_or(anyhow!("No source ID provided"))?,
                    month,
                    year,
                    quantity,
                    notes,
                    certainty,
                )
            };
            let newid = sample.insert(db).await?;
            println!("Added sample {newid} to database");
            Ok(())
        }
        SampleCommands::Remove { id } => {
            Sample::delete_id(&id, db).await?;
            Ok(())
        }
        SampleCommands::Modify {
            id,
            taxon,
            source,
            month,
            year,
            quantity,
            notes,
            certain,
            uncertain,
        } => {
            let oldsample = Sample::load(id, db).await?;
            let mut sample = oldsample.clone();
            if taxon.is_none()
                && source.is_none()
                && month.is_none()
                && year.is_none()
                && quantity.is_none()
                && notes.is_none()
                && !certain
                && !uncertain
            {
                println!("Interactively modifying sample {id}. Press <esc> to skip any field.");
                let current = sample.taxon.object()?;
                println!("Current taxon: {}. {}", current.id, current.complete_name);
                if let Some(id) = TaxonIdPrompt::new("Taxon:", db).prompt_skippable() {
                    sample.taxon = ExternalRef::Stub(id);
                }

                let current = sample.source.object()?;
                println!("Current source: {}. {}", current.id, current.name);
                if let Some(id) = SourceIdPrompt::new("Source:", user.id, db).prompt_skippable() {
                    sample.source = ExternalRef::Stub(id);
                }

                println!(
                    "Current month: {}",
                    sample
                        .month
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "<missing>".into())
                );
                if let Some(month) = month_prompt().prompt_skippable()? {
                    sample.month = Some(month);
                }

                println!(
                    "Current year: {}",
                    sample
                        .year
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "<missing>".into())
                );
                if let Some(year) = inquire::CustomType::<u32>::new("Year:").prompt_skippable()? {
                    sample.year = Some(year);
                }

                println!(
                    "Current quantity: {}",
                    sample
                        .quantity
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "<missing>".into())
                );
                if let Some(quantity) =
                    inquire::CustomType::<f64>::new("Quantity (grams):").prompt_skippable()?
                {
                    sample.quantity = Some(quantity);
                }

                println!(
                    "Current notes: {}",
                    sample
                        .notes
                        .as_ref()
                        .cloned()
                        .map(|mut v| {
                            v.insert(0, '\n');
                            v.replace('\n', "\n   ")
                        })
                        .unwrap_or_else(|| "<missing>".into())
                );
                if let Some(notes) = inquire::Editor::new("Notes:")
                    .with_predefined_text(sample.notes.as_deref().unwrap_or_default())
                    .prompt_skippable()?
                {
                    sample.notes = Some(notes);
                }

                println!("Current certainty: {}", sample.certainty);
                if let Some(val) = inquire::Confirm::new("Uncertain ID?")
                    .with_default(false)
                    .prompt_skippable()?
                {
                    sample.certainty = match val {
                        true => Certainty::Uncertain,
                        false => Certainty::Certain,
                    };
                };

                if !inquire::Confirm::new("Save to database?")
                    .with_default(false)
                    .prompt()?
                {
                    return Err(anyhow!("Aborted"));
                }
            } else {
                if let Some(taxon) = taxon {
                    sample.taxon = ExternalRef::Stub(taxon);
                }
                if let Some(source) = source {
                    sample.source = ExternalRef::Stub(source);
                }
                if let Some(month) = month {
                    sample.month = Some(month);
                }
                if let Some(year) = year {
                    sample.year = Some(year.into());
                }
                if let Some(notes) = notes {
                    sample.notes = Some(notes);
                }
                if let Some(quantity) = quantity {
                    sample.quantity = Some(quantity.into());
                }
                match (certain, uncertain) {
                    (true, false) => sample.certainty = Certainty::Certain,
                    (false, true) => sample.certainty = Certainty::Uncertain,
                    // should never happen due to cli arg conflict definitions
                    (true, true) => {
                        return Err(anyhow!("Sample cannot be both certain and uncertain"));
                    }
                    _ => (),
                }
            }
            if oldsample != sample {
                sample.update(db).await?;
                println!("Modified sample...");
                let str = output::format_one(
                    SampleRowDetails::new(&mut sample, db).await?,
                    output::OutputFormat::Table,
                )?;
                println!("{str}");
            } else {
                println!("Sample unchanged.")
            }
            Ok(())
        }
        SampleCommands::Stats { all } => {
            let filter = match all {
                false => {
                    let mut builder = and();
                    builder = builder.push(sample::Filter::Quantity(Cmp::NotEqual, 0.0));
                    Some(builder.build())
                }
                _ => None,
            };
            let stats = Sample::stats(filter, db).await?;
            println!("Collection stats");
            let mut builder = tabled::builder::Builder::new();
            builder.push_record(["Object", "No."]);
            builder.push_record(["Samples", &stats.nsamples.to_string()]);
            builder.push_record(["Taxa", &stats.ntaxa.to_string()]);
            builder.push_record(["Sources", &stats.nsources.to_string()]);
            println!("{}\n", builder.build().styled());
            Ok(())
        }
    }
}

fn month_prompt<'p>() -> inquire::CustomType<'p, time::Month> {
    inquire::CustomType::<time::Month>::new("Month:").with_parser(&|val: &str| {
        let n: u8 = val.parse().map_err(|_| ())?;
        time::Month::try_from(n).map_err(|_| ())
    })
}

fn format_full_samples(samples: Vec<Sample>, format: output::OutputFormat) -> Result<String> {
    let records = samples
        .into_iter()
        .map(|s| SampleRowFull::new(s, &format))
        .collect::<Result<Vec<_>, _>>()?;
    output::format_seq(records, format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::OutputFormat;
    use libseed::{
        source::Source,
        taxonomy::{Rank, Taxon},
    };
    use serde_json::{Value, json};

    fn sample() -> Sample {
        let mut sample = Sample::new(42, 1, 7, None, Some(2024), None, None, Certainty::Certain);
        sample.id = 10;
        sample.taxon = Taxon {
            id: 42,
            rank: Rank::Species,
            complete_name: "Example".into(),
            name1: None,
            name2: None,
            name3: None,
            vernaculars: vec![],
            native_status: None,
            parentid: None,
            seq: None,
            germination: None,
        }
        .into();
        sample.source = Source {
            id: 7,
            name: "Garden, North".into(),
            description: None,
            latitude: None,
            longitude: None,
            userid: 1,
        }
        .into();
        sample
    }

    #[test]
    fn full_sample_exports_include_related_ids() -> Result<()> {
        let expected = json!([{
            "id": 10,
            "taxon": {"id": 42, "name": "Example"},
            "source": {"id": 7, "name": "Garden, North"},
            "date": "2024",
            "quantity": null,
        }]);
        let json = format_full_samples(vec![sample()], OutputFormat::Json)?;
        let yaml = format_full_samples(vec![sample()], OutputFormat::Yaml)?;
        assert_eq!(serde_json::from_str::<Value>(&json)?, expected);
        assert_eq!(serde_yaml::from_str::<Value>(&yaml)?, expected);
        Ok(())
    }

    #[test]
    fn full_sample_csv_and_table_keep_display_names() -> Result<()> {
        let mut sample = sample();
        sample.certainty = Certainty::Uncertain;
        let csv = format_full_samples(vec![sample.clone()], OutputFormat::Csv)?;
        assert_eq!(
            csv,
            "id,taxon,source,date,quantity\n10,Example(?),\"Garden, North\",2024,\n"
        );
        let table = format_full_samples(vec![sample], OutputFormat::Table)?;
        assert!(table.contains("Example(?)"));
        assert!(table.contains("Garden, North"));
        Ok(())
    }
}
